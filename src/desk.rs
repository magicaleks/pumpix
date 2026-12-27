//! A wallet that trades: the `Trader` with the RPC node and the leaders behind it.

use std::sync::Arc;
use std::time::Duration;

use tokio::task::JoinSet;
use tokio::time::sleep;

use crate::engine::event::Receipt;
use crate::engine::{self, Tx};
use crate::feed::{Landed, Update};
use crate::http::BoxError;
use crate::pump::curve;
use crate::pump::events::Logged;
use crate::pump::instructions::{self, buyback_wallet, reserves, GLOBAL, LOADED, SELL_UNITS};
use crate::rpc::{Blockhash, EpochInfo, Rpc, Statuses, TokenAccount};
use crate::run::{now_ms, TICK};
use crate::solana::{ata, close_ata, compute_budget, sign, Keypair, Signature};
use crate::tpu::Tpu;
use crate::trade::{self, Trader};

const BLOCKHASH_MS: f64 = 2000.0;
const CHECK_MS: f64 = 500.0;
/// The most signatures the node takes at once.
const SIGNATURES: usize = 256;

const SIGNATURE_LAMPORTS: u64 = 5000;
/// Deposit for a token account of a pump coin.
const RENT_LAMPORTS: u64 = 2_074_080;
const CLOSE_UNITS: u32 = 20_000;
/// Priority fee for closing an account, a small part of the deposit it returns.
const CLOSE_FEE_LAMPORTS: u64 = 10_000;
const CLOSE_WAIT: Duration = Duration::from_secs(5);

enum Answer {
    Sent,
    /// With the time it was asked for.
    Blockhash(Blockhash, f64),
    Statuses(EpochInfo, Vec<Signature>, Statuses),
    Transaction(Option<Landed>),
}

pub struct Desk {
    pub trader: Trader,
    rpc: Arc<Rpc>,
    tpu: Arc<Tpu>,
    tasks: JoinSet<Result<Answer, BoxError>>,
    /// Unix ms of the last requests for a blockhash and for statuses.
    renewed: f64,
    checked: f64,
}

impl Desk {
    /// Sells what an earlier session left on the wallet.
    pub async fn open(
        settings: trade::Settings,
        engine: &engine::Settings,
        wallet: Keypair,
        rpc: Rpc,
    ) -> Result<Self, BoxError> {
        let trade::Settings { fee_lamports, max_fee_lamports } = settings;
        if fee_lamports == 0 || fee_lamports > max_fee_lamports {
            return Err("fee_lamports is not from 1 to max_fee_lamports".into());
        }
        if engine.sell_attempts == 0 {
            return Err("sell_attempts is 0: nothing would be sold".into());
        }
        let rpc = Arc::new(rpc);
        let global = rpc.account(&GLOBAL).await?.ok_or("pump has no settings on this chain")?;
        let buyback = buyback_wallet(&global.data)?;
        let asked = now_ms();
        let blockhash = rpc.latest_blockhash().await?;
        let last_valid_block_height = blockhash.last_valid_block_height;
        let tpu = Tpu::start(&rpc).await?;
        let mut tasks = JoinSet::new();
        let (served, node) = (tpu.clone(), rpc.clone());
        tasks.spawn(async move {
            served.serve(node).await;
            unreachable!("the TPU is served without end")
        });
        let trader = Trader::new(settings, engine.sell_attempts, wallet, buyback, blockhash, asked);
        let mut desk = Self { trader, rpc, tpu, tasks, renewed: asked, checked: 0.0 };

        desk.sell_leftovers(0).await?;
        // Until then a transaction of the earlier session can still land. The pause lets other
        // nodes behind the same URL reach the slot too.
        let slot = loop {
            let epoch = desk.rpc.epoch_info().await?;
            desk.tpu.seen(epoch.absolute_slot);
            sleep(Duration::from_secs(1)).await;
            if epoch.block_height > last_valid_block_height {
                break epoch.absolute_slot;
            }
        };
        if !desk.sell_leftovers(slot).await? {
            return Err("tokens of an earlier session are not sold".into());
        }
        if let Err(e) = desk.close_empty(slot).await {
            eprintln!("[trade] empty token accounts: {e}");
        }
        desk.trader.watched = true;
        Ok(desk)
    }

    /// Fails if the balance does not cover the limits of the engine. `result` is that of the day
    /// so far, lamports.
    pub async fn check_balance(&self, engine: &engine::Settings, result: i64) -> Result<(), BoxError> {
        let buy = engine.max_buy_lamports as u128 * (10_000 + engine.slippage_bps) as u128 / 10_000;
        let position = buy + (RENT_LAMPORTS + self.trader.settings.max_fee_lamports) as u128;
        let loss = engine.daily_loss_lamports.saturating_sub(result.min(0).unsigned_abs());
        let needed = engine.max_positions as u128 * position + loss as u128;
        let balance = self.rpc.balance(&self.trader.wallet.public).await?;
        if (balance as u128) < needed {
            let [balance, needed] = [balance as f64, needed as f64].map(|lamports| lamports / 1e9);
            return Err(format!("the wallet has {balance:.4} SOL, the limits need {needed:.4} SOL").into());
        }
        Ok(())
    }

    /// Sells the tokens of coins still on their curve, by a node that has reached `min_slot`.
    /// Returns whether all of them are sold.
    async fn sell_leftovers(&mut self, min_slot: u64) -> Result<bool, BoxError> {
        let owner = self.trader.wallet.public;
        let asked = now_ms();
        let blockhash = self.rpc.latest_blockhash().await?;
        let mut orders = Vec::new();
        let mut sold = true;
        for TokenAccount { address, token_program, mint, tokens } in self.rpc.token_accounts(&owner, min_slot).await? {
            if tokens == 0 {
                continue;
            }
            let curve = self.rpc.account(&instructions::curve(&mint)).await?;
            let reserves = match curve.filter(|c| c.owner == instructions::PROGRAM) {
                Some(curve) if address == ata(&owner, &token_program, &mint) => reserves(&curve.data)?,
                _ => None,
            };
            let Some(reserves) = reserves else {
                eprintln!("[trade] {tokens} of {mint} stay on the wallet: no curve buys them");
                continue;
            };
            if curve::sell(tokens, reserves, false).lamports <= self.trader.settings.fee_lamports + SIGNATURE_LAMPORTS {
                eprintln!("[trade] {tokens} of {mint} stay on the wallet: they are worth less than the fee");
                continue;
            }
            // A process restarted over and over must not pay each time for a sale that cannot pass.
            let sale = instructions::trade(false, owner, mint, token_program, self.trader.buyback_wallet, tokens, 0);
            let sale = [&compute_budget(SELL_UNITS, 0, LOADED)[..], &[sale]].concat();
            let simulation = self.rpc.simulate(&sign(&self.trader.wallet, &sale, blockhash.hash).0).await?;
            if let Some(err) = simulation.err {
                eprintln!("[trade] {mint} cannot be sold: {err}");
                sold = false;
                continue;
            }
            self.trader.created(mint, token_program);
            orders.push(Tx::Sell { mint, tokens });
        }
        self.trader.renew(blockhash, asked);
        let mut tick = tokio::time::interval(TICK);
        self.send(orders, now_ms());
        while !self.trader.idle() {
            tokio::select! {
                _ = tick.tick() => {}
                result = self.answer() => result?,
            }
            let now = now_ms();
            let (receipts, faults) = self.trader.settle(now)?;
            for receipt in receipts {
                if let Receipt::Filled { mint, lamports, .. } = receipt {
                    eprintln!("[trade] sold leftover {mint} for {:.4} SOL", lamports as f64 / 1e9);
                }
            }
            for fault in faults {
                eprintln!("[trade] {fault}");
                sold = false;
            }
            self.send(Vec::new(), now);
        }
        Ok(sold)
    }

    /// Returns the deposits of the empty token accounts to the wallet.
    async fn close_empty(&self, min_slot: u64) -> Result<(), BoxError> {
        let wallet = &self.trader.wallet;
        let owner = wallet.public;
        let empty = async || -> Result<Vec<TokenAccount>, BoxError> {
            let mut accounts = self.rpc.token_accounts(&owner, min_slot).await?;
            accounts.retain(|a| a.tokens == 0 && a.address == ata(&owner, &a.token_program, &a.mint));
            Ok(accounts)
        };
        let accounts = empty().await?;
        if accounts.is_empty() {
            return Ok(());
        }
        let blockhash = self.rpc.latest_blockhash().await?;
        let budget = compute_budget(CLOSE_UNITS, CLOSE_FEE_LAMPORTS * 1_000_000 / CLOSE_UNITS as u64, LOADED);
        for TokenAccount { token_program, mint, .. } in accounts {
            let instructions = [&budget[..], &[close_ata(owner, token_program, mint)]].concat();
            self.tpu.send(&sign(wallet, &instructions, blockhash.hash).0).await?;
        }
        sleep(CLOSE_WAIT).await;
        for account in empty().await? {
            eprintln!("[trade] the empty token account {} is not closed", account.address);
        }
        Ok(())
    }

    /// Takes what the feed brings.
    pub fn see(&mut self, update: &Update) {
        match update {
            Update::Logged(Logged::Created { coin, token_program }) => {
                self.tpu.seen(coin.place.slot);
                self.trader.created(coin.mint, *token_program);
            }
            Update::Logged(Logged::Trade(trade)) => self.tpu.seen(trade.place.slot),
            Update::Landed(landed) => self.trader.landed(landed.clone(), false),
            Update::Gap { .. } => {}
        }
    }

    /// Waits for a background task and takes its answer. Fails if the task panicked; a request
    /// that failed is made again by `send`.
    pub async fn answer(&mut self) -> Result<(), BoxError> {
        match self.tasks.join_next().await.expect("one task never ends")? {
            Ok(Answer::Sent | Answer::Transaction(None)) => {}
            Ok(Answer::Blockhash(blockhash, asked)) => self.trader.renew(blockhash, asked),
            Ok(Answer::Statuses(epoch, signatures, statuses)) => {
                self.tpu.seen(statuses.slot);
                for signature in self.trader.check(&epoch, &signatures, &statuses) {
                    let rpc = self.rpc.clone();
                    self.tasks.spawn(async move { Ok(Answer::Transaction(rpc.transaction(&signature).await?)) });
                }
            }
            Ok(Answer::Transaction(Some(landed))) => self.trader.landed(landed, true),
            Err(e) => eprintln!("[trade] {e}"),
        }
        Ok(())
    }

    /// Sends the transactions due and asks the node for what the trader needs to know.
    pub fn send(&mut self, orders: Vec<Tx>, now: f64) {
        for tx in self.trader.send(orders, now) {
            let tpu = self.tpu.clone();
            self.tasks.spawn(async move { tpu.send(&tx).await.map(|()| Answer::Sent) });
        }
        if now - self.renewed >= BLOCKHASH_MS {
            self.renewed = now;
            let rpc = self.rpc.clone();
            self.tasks.spawn(async move { Ok(Answer::Blockhash(rpc.latest_blockhash().await?, now)) });
        }
        if now - self.checked >= CHECK_MS {
            self.checked = now;
            for signatures in self.trader.pending().chunks(SIGNATURES) {
                let (rpc, signatures) = (self.rpc.clone(), signatures.to_vec());
                self.tasks.spawn(async move {
                    let epoch = rpc.epoch_info().await?;
                    let statuses = rpc.signature_statuses(&signatures).await?;
                    Ok(Answer::Statuses(epoch, signatures, statuses))
                });
            }
        }
    }
}
