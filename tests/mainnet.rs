//! Checks against the chain itself. Nothing is sent.

use pumpix::http::BoxError;
use pumpix::key::Key;
use pumpix::pump::curve::{buy, tokens_for};
use pumpix::pump::instructions::{buyback_wallet, curve, reserves, trade, BUY_UNITS, GLOBAL, LOADED, SELL_UNITS};
use pumpix::rpc::Rpc;
use pumpix::solana::{close_ata, compute_budget, create_ata, sign, Keypair};

const LAMPORTS: u64 = 10_000_000;

/// `MINT` is a coin still on its curve that the wallet of `WALLET_KEY` does not hold.
#[tokio::test]
#[ignore = "needs WALLET_KEY, RPC_URL and MINT"]
async fn our_trades_pass_a_simulation() -> Result<(), BoxError> {
    let wallet = Keypair::from_base58(&std::env::var("WALLET_KEY")?)?;
    let rpc = Rpc::new(&std::env::var("RPC_URL")?)?;
    let mint: Key = serde_json::from_value(std::env::var("MINT")?.into())?;

    let program = rpc.account(&mint).await?.ok_or("no such coin")?.owner;
    let state = rpc.account(&curve(&mint)).await?.ok_or("the coin has no curve")?;
    let reserves = reserves(&state.data)?.ok_or("nothing can be sold to the curve")?;
    let buyback = buyback_wallet(&rpc.account(&GLOBAL).await?.ok_or("pump has no settings")?.data)?;

    let user = wallet.public;
    let tokens = tokens_for(LAMPORTS, reserves);
    let limit = buy(tokens, reserves, false).ok_or("the curve has nothing to sell")?.lamports * 2;
    let mut instructions = compute_budget(BUY_UNITS + SELL_UNITS, 0, LOADED).to_vec();
    instructions.extend([
        create_ata(user, program, mint),
        trade(true, user, mint, program, buyback, tokens, limit),
        trade(false, user, mint, program, buyback, tokens, 0),
        close_ata(user, program, mint),
    ]);
    let (tx, _) = sign(&wallet, &instructions, rpc.latest_blockhash().await?.hash);
    let simulation = rpc.simulate(&tx).await?;
    println!("compute units: {:?}", simulation.units_consumed);
    println!("bytes loaded: {:?}", simulation.loaded_accounts_data_size);
    assert_eq!(simulation.err, None, "{:#?}", simulation.logs);
    Ok(())
}
