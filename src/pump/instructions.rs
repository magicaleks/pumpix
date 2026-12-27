//! Trades of a coin quoted in SOL, by the v3 instructions of pump.fun.

use std::io;
use std::ops::Range;

use crate::cursor::Cursor;
use crate::key::Key;
use crate::pump::curve::Reserves;
use crate::pump::events;
use crate::solana::{ata, key, pda, Account, Instruction, SYSTEM, TOKEN};

pub const PROGRAM: Key = key(events::PROGRAM);
const WRAPPED_SOL: Key = key("So11111111111111111111111111111111111111112");

/// Settings of the program.
pub const GLOBAL: Key = key("4wTV1YmiEkRvAtNtsSGPtUrqRYQMe5SKy2uB4Jjaxnjf");
const EVENT_AUTHORITY: Key = key("Ce6TQqeHC9p8KetsN6JsjHK7UTZk7nasjjnr7XxXp9F1");
const FEE_CONFIG: Key = key("8Wf5TiAheLUqBrKXeYg2JtAFFMWtKdG2BSFgqUcPVwTt");

/// `sha256("global:<name>")[..8]`, the Anchor instruction discriminators.
const BUY_V3: [u8; 8] = [7, 5, 29, 196, 245, 23, 101, 80];
const SELL_V3: [u8; 8] = [28, 146, 222, 119, 38, 196, 105, 213];

/// `sha256("account:Global")[..8]`, the Anchor account discriminator.
const GLOBAL_ACCOUNT: [u8; 8] = [167, 232, 232, 177, 200, 108, 114, 127];
/// `initialized` to `is_cashback_enabled` of `Global`.
const GLOBAL_BEFORE_BUYBACK: usize = 733;

/// `sha256("account:BondingCurve")[..8]`, the Anchor account discriminator.
const CURVE_ACCOUNT: [u8; 8] = [23, 183, 248, 55, 96, 216, 172, 96];
/// `real_token_reserves` to `token_total_supply` of `BondingCurve`.
const CURVE_BEFORE_COMPLETE: usize = 24;
/// Where `is_mayhem_mode`, `is_cashback_coin` and `quote_mint` lie in the account, all zero for
/// a coin of the kind that `events` tells of. The oldest accounts end before them.
const CURVE_KIND: Range<usize> = 81..115;

/// Limits of compute units: a buy that also creates the token account, a sell that also closes
/// it. The searches for addresses in the programs cost a different amount for each coin; the
/// sell limit covers any coin whose buy fitted into its own.
pub const BUY_UNITS: u32 = 100_000;
pub const SELL_UNITS: u32 = 85_000;
/// Limit of loaded bytes for either. Most of it is the code of pump and of Token-2022.
pub const LOADED: u32 = 16 << 20;

/// A wallet that takes the buyback fee of a trade, from the data of the `GLOBAL` account.
pub fn buyback_wallet(global: &[u8]) -> io::Result<Key> {
    let mut c = Cursor(global);
    if c.take()? != GLOBAL_ACCOUNT {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("{GLOBAL} is not the settings of pump")));
    }
    c.skip(GLOBAL_BEFORE_BUYBACK)?;
    Ok(Key(c.take()?))
}

/// The account of a coin's curve.
pub fn curve(mint: &Key) -> Key {
    pda(&[b"bonding-curve", &mint.0], &PROGRAM)
}

/// Reserves from the data of a curve's account. `None` for a complete curve and for one of a
/// mayhem or cashback coin, of a coin not quoted in SOL or of a very old one.
pub fn reserves(curve: &[u8]) -> io::Result<Option<Reserves>> {
    let mut c = Cursor(curve);
    if c.take()? != CURVE_ACCOUNT {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "not the account of a curve"));
    }
    let reserves = Reserves { virtual_token: c.u64()?, virtual_sol: c.u64()? };
    c.skip(CURVE_BEFORE_COMPLETE)?;
    let complete = c.flag()?;
    let ordinary = curve.get(CURVE_KIND).is_some_and(|kind| kind.iter().all(|&byte| byte == 0));
    Ok((!complete && ordinary).then_some(reserves))
}

/// `limit` is the most to pay on a buy and the least to receive on a sell, lamports with fees.
/// The token account of `user` must exist.
pub fn trade(
    buy: bool,
    user: Key,
    mint: Key,
    token_program: Key,
    buyback_wallet: Key,
    tokens: u64,
    limit: u64,
) -> Instruction {
    let curve = curve(&mint);
    let accounts = vec![
        Account::read(GLOBAL),
        Account::read(mint),
        Account::read(WRAPPED_SOL),
        Account::read(token_program),
        Account::read(TOKEN),
        Account::write(curve),
        Account::write(ata(&curve, &token_program, &mint)),
        Account::write(ata(&curve, &TOKEN, &WRAPPED_SOL)),
        Account::write(user),
        Account::write(ata(&user, &token_program, &mint)),
        Account::write(ata(&user, &TOKEN, &WRAPPED_SOL)),
        Account::write(pda(&[b"user_volume_accumulator", &user.0], &PROGRAM)),
        Account::read(FEE_CONFIG),
        Account::write(buyback_wallet),
        Account::read(SYSTEM),
        Account::read(EVENT_AUTHORITY),
        Account::read(PROGRAM),
    ];
    let discriminator = if buy { BUY_V3 } else { SELL_V3 };
    Instruction {
        program: PROGRAM,
        accounts,
        data: [discriminator, tokens.to_le_bytes(), limit.to_le_bytes()].concat(),
    }
}

#[cfg(test)]
mod tests {
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine;

    use super::*;
    use crate::solana::TOKEN_2022;

    const BUYBACK: Key = key("5cjcW9wExnJJiqgLjq7DEG75Pm6JBgE1hNv4B2vHXUW6");

    #[test]
    fn a_buy_matches_a_landed_one() {
        let user = key("ssssswdk4RR8HqkE3uwUWzDbd6mXFTTPjcXBKNzQ57E");
        let mint = key("3zKDJh6Uax6VaJftye1FuR4cYc5QUzJgBehFkxr9pump");
        let buy = trade(true, user, mint, TOKEN_2022, BUYBACK, 3_402_224_430_788, 285_412_241);
        let accounts = [
            Account::read(key("4wTV1YmiEkRvAtNtsSGPtUrqRYQMe5SKy2uB4Jjaxnjf")),
            Account::read(mint),
            Account::read(key("So11111111111111111111111111111111111111112")),
            Account::read(TOKEN_2022),
            Account::read(key("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA")),
            Account::write(key("27PZKNpzcfVksZJ4w6jVUbQePqDeMRAmSKsCaog63pjf")),
            Account::write(key("FE1J2AqVmNPK5v3kXFQ1uJTqcsHKk7r49NrSYMXwjwBk")),
            Account::write(key("3nn9M3cvZZrwXQMcnUSaghpUBjpGCn1rUBASuzTCt2V9")),
            Account::write(user),
            Account::write(key("DmprNZpr546Kmv3NvhCEJvfLckkbk5ytYFbWk9bWpTSH")),
            Account::write(key("4qvEb9byfVT3TPH8d61RE9t54UNLWoiiNg8KGEybrZpA")),
            Account::write(key("2wzXMxGx4sdwNUk9DpRR17B9wj16jY1B6n6Yeiokf5yi")),
            Account::read(key("8Wf5TiAheLUqBrKXeYg2JtAFFMWtKdG2BSFgqUcPVwTt")),
            Account::write(BUYBACK),
            Account::read(key("11111111111111111111111111111111")),
            Account::read(key("Ce6TQqeHC9p8KetsN6JsjHK7UTZk7nasjjnr7XxXp9F1")),
            Account::read(key("6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P")),
        ];
        assert_eq!(buy.accounts, accounts);
        assert_eq!(
            buy.data,
            b"\x07\x05\x1d\xc4\xf5\x17\x65\x50\xc4\xee\x60\x24\x18\x03\x00\x00\x91\x0b\x03\x11\x00\x00\x00\x00"
        );
    }

    #[test]
    fn a_sell_matches_a_landed_one() {
        let user = key("654TfPFHWDPWhcra8Jr5SczMV2suQr37HQNDFHN5anDf");
        let mint = key("7qM6vWkT7PTN6S5ShCJSgk6atXX9n3dNkshfrGTWpump");
        let sell = trade(false, user, mint, TOKEN_2022, BUYBACK, 14_041_313_871_658, 1);
        let accounts = [
            Account::read(key("4wTV1YmiEkRvAtNtsSGPtUrqRYQMe5SKy2uB4Jjaxnjf")),
            Account::read(mint),
            Account::read(key("So11111111111111111111111111111111111111112")),
            Account::read(TOKEN_2022),
            Account::read(key("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA")),
            Account::write(key("CCjTVLAfYYLvgLSwAQJj5mpQ4qaKTcynSW714fzfY6Fh")),
            Account::write(key("Ht48u2SGRFCFDVeZg3VqoVh2idGimhrEqkaFzapKATYR")),
            Account::write(key("5EnhS4zU5KNqEs2icqpKTy6pBJwZRvDytFbihCtmTKnP")),
            Account::write(user),
            Account::write(key("DCjBWFQSHsAic1iY2QFrrSUVyQateFJ2UkBdRLqx4pEA")),
            Account::write(key("HuUcNPG5xBZvHK6UVE1CgoPKaANyB1thx15CVk9i7XVC")),
            Account::write(key("82ijq5vhQND3KhKCCXD4EB5zb32kJzJF3N1vPSBAhCUv")),
            Account::read(key("8Wf5TiAheLUqBrKXeYg2JtAFFMWtKdG2BSFgqUcPVwTt")),
            Account::write(BUYBACK),
            Account::read(key("11111111111111111111111111111111")),
            Account::read(key("Ce6TQqeHC9p8KetsN6JsjHK7UTZk7nasjjnr7XxXp9F1")),
            Account::read(key("6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P")),
        ];
        assert_eq!(sell.accounts, accounts);
        assert_eq!(
            sell.data,
            b"\x1c\x92\xde\x77\x26\xc4\x69\xd5\x2a\x87\x86\x3f\xc5\x0c\x00\x00\x01\x00\x00\x00\x00\x00\x00\x00"
        );
    }

    #[test]
    fn the_fixed_addresses_follow_from_their_seeds() {
        let fees = key("pfeeUxB6jkeY1Hxd7CsFCAjcbHA9rWtchMGdZ6VojVZ");
        assert_eq!(pda(&[b"global"], &PROGRAM), GLOBAL);
        assert_eq!(pda(&[b"__event_authority"], &PROGRAM), EVENT_AUTHORITY);
        assert_eq!(pda(&[b"fee_config", &PROGRAM.0], &fees), FEE_CONFIG);
    }

    #[test]
    fn the_buyback_wallet_is_read_from_the_settings() {
        let mut global = STANDARD
            .decode(concat!(
                "p+joschscn8B07uMqzQc4FKEV/LDgX0yeEQZY9zVX+1YuiTJmd2sAqoXbLKEtbxQlcw0MBaT4s9o4iJLQYxjnEXIpoVY",
                "aFoIbQAQ2EfjzwMAAKwj/AYAAAAAeMX7UdECAACAxqR+jQMAXwAAAAAAAAAf6nQ58860xO9Lucx77kChpiYXG2hBX+3t",
                "QLeolW+E5wHB4eQAAAAAAAUAAAAAAAAAIw4aouGuFB2Av47Cwk0D30dAGkzxbqmEZAaYWaxLEaeGZMbtYvZf2F4BetBU",
                "I28u9ir0UbbwFd99FuEtSuRvi5wa4dtrsLhoxk+f41ywP8aDEbkpcMyMosUfIHDcBgSgvwGHrSds7/DZL9txKbAI5xTr",
                "12i65ZDD7TenD6QqzTHDjgluyPYe9YhbOGld1hJ8Guy253GjqLxBjGkARDXNvMtuvDsOAP8lUxGShjOeVF/4+pBX5WcF",
                "a9Vt3CSC5GnJ3Qa2zAnAV8LPW4qda5xQ5VytaIxn5wcWiSRT22AAj1Qf6nQ58860xO9Lucx77kChpiYXG2hBX+3tQLeo",
                "lW+E5wchXZlAeTaU4RYGbORZuBj9+bugx7QbeD+joSDKQZUyAaKLX9JqtHmmqcxsv2sLI+thiFo3HgEgrKkTvu89E4p4",
                "6JMUH7GOnxV02BDheOGeMGBOMXWqLkoy38hgByfRBwkBNYRTYlYJT5EoGRJ++k5Ea0MzcheT0Th2+arb89x9C19udQGC",
                "IPlCZ3ADI3tNa0U3WbSlxpC1nDXZuxh6CQy9KjOYep67E2eZq1mSWxPl3Iswgd8AXbQnwUePpG/4w0egdOlUPz43otBG",
                "Inrdy06cd0xEJYxD7fJKqKrh8AIUZlvaTDjNbbdDj1m0CLuew7TKnorR8fJGU8SZtXlsINv5sy3dnuo/ObNyEVxxhHwY",
                "Rc+lNsaFB04DDkTQId4++eNcTLeA8I7i/uhL7ERqV3gl2mjUOfqKXaOwxc/1D2P0VGsBQ55lEMA9ZfrZMeidBL4Ltw1R",
                "lx9RxBX7NEwH20GfISI=",
            ))
            .unwrap();
        assert_eq!(buyback_wallet(&global).unwrap(), key("5YxQFdt3Tr9zJLvkFccqXVUwhdTWJQc1fFg2YPbxvxeD"));
        assert!(buyback_wallet(&global[..772]).is_err());
        global[0] ^= 1;
        assert!(buyback_wallet(&global).is_err());
    }

    #[test]
    fn the_reserves_are_those_of_a_curve_that_can_be_sold_to() {
        let account = STANDARD
            .decode(concat!(
                "F7f4N2DYrGBjq9dH488DANqsI/wGAAAAYxPF+1HRAgDaAAAAAAAAAACAxqR+jQMAACEQmh5UtghpDu4EJizfTBXK7rOm",
                "rGue9l4wUaCccfU3AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==",
            ))
            .unwrap();
        let live = Reserves { virtual_token: 1_072_999_999_974_243, virtual_sol: 30_000_000_218 };
        assert_eq!(reserves(&account).unwrap(), Some(live));
        for flag in [48, 81, 82, 83] {
            let mut account = account.clone();
            account[flag] = 1;
            assert_eq!(reserves(&account).unwrap(), None, "{flag}");
        }
        assert_eq!(reserves(&account[..81]).unwrap(), None);
        assert!(reserves(&account[1..]).is_err());
    }
}
