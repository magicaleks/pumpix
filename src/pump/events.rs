//! pump.fun bonding-curve events from transaction logs.

use std::fmt::Display;
use std::io;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;

use crate::cursor::Cursor;
use crate::engine::event::{Coin, Place, Trade};
use crate::key::Key;
use crate::pump::curve::Reserves;

pub const PROGRAM: &str = "6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P";

/// `sha256("event:<Name>")[..8]`, the Anchor event discriminators.
const TRADE_EVENT: [u8; 8] = [189, 219, 127, 211, 78, 230, 97, 238];
const CREATE_EVENT: [u8; 8] = [27, 114, 169, 77, 222, 235, 99, 118];

/// `quote_mint` of a curve quoted in SOL.
const QUOTE_SOL: [u8; 32] = [0; 32];

const TIMESTAMP: usize = 8;
/// `real_sol_reserves` to `last_update_timestamp` of `TradeEvent`.
const TRADE_BEFORE_NAME: usize = 145;
/// `cashback_fee_basis_points`, `cashback`, `buyback_fee_basis_points`, `buyback_fee`.
const TRADE_FEES: usize = 32;
/// A shareholder: address and `u16` share.
const SHAREHOLDER: usize = 34;
/// `bonding_curve` and `user` of `CreateEvent`.
const CREATE_BEFORE_CREATOR: usize = 64;
const TOTAL_SUPPLY: usize = 8;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Logged {
    Created { coin: Coin, token_program: Key },
    Trade(Trade),
}

/// `None` for a mayhem coin or a curve not quoted in SOL.
fn trade(data: &[u8], place: Place, time: f64) -> io::Result<Option<Logged>> {
    let mut c = Cursor(data);
    let mint = Key(c.take()?);
    let sol = c.u64()?;
    let tokens = c.u64()?;
    let buy = c.flag()?;
    let wallet = Key(c.take()?);
    c.skip(TIMESTAMP)?;
    let virtual_sol = c.u64()?;
    let virtual_token = c.u64()?;
    c.skip(TRADE_BEFORE_NAME)?;
    c.skip_string()?;
    let mayhem = c.flag()?;
    c.skip(TRADE_FEES)?;
    let shareholders = c.u32()? as usize;
    c.skip(shareholders * SHAREHOLDER)?;
    if mayhem || c.take()? != QUOTE_SOL {
        return Ok(None);
    }
    let reserves = Reserves { virtual_token, virtual_sol };
    Ok(Some(Logged::Trade(Trade { mint, wallet, buy, tokens, sol, reserves, place, time })))
}

/// `None` for a mayhem coin or a curve that does not start as the standard one, such as one
/// quoted in USDC.
fn create(data: &[u8], place: Place, time: f64) -> io::Result<Option<Logged>> {
    let mut c = Cursor(data);
    for _ in 0..3 {
        c.skip_string()?;
    }
    let mint = Key(c.take()?);
    c.skip(CREATE_BEFORE_CREATOR)?;
    let creator = Key(c.take()?);
    c.skip(TIMESTAMP)?;
    let reserves = Reserves { virtual_token: c.u64()?, virtual_sol: c.u64()? };
    let real_token = c.u64()?;
    c.skip(TOTAL_SUPPLY)?;
    let token_program = Key(c.take()?);
    let mayhem = c.flag()?;
    let standard = !mayhem && reserves == Reserves::FRESH && real_token == Reserves::FRESH.real_token();
    Ok(standard.then_some(Logged::Created { coin: Coin { mint, creator, place, time }, token_program }))
}

/// Appends the trades and creations that pump itself logged, in log order.
pub fn events(logs: &[String], place: Place, time: f64, out: &mut Vec<Logged>) -> io::Result<()> {
    let mut stack: Vec<&str> = Vec::new();
    for line in logs {
        let Some(rest) = line.strip_prefix("Program ") else { continue };
        if let Some(data) = rest.strip_prefix("data: ") {
            if stack.last() != Some(&PROGRAM) {
                continue;
            }
            let invalid =
                |e: &dyn Display| io::Error::new(io::ErrorKind::InvalidData, format!("pump event {data}: {e}"));
            let bytes = STANDARD.decode(data).map_err(|e| invalid(&e))?;
            let event = match bytes.split_first_chunk() {
                Some((&TRADE_EVENT, body)) => trade(body, place, time),
                Some((&CREATE_EVENT, body)) => create(body, place, time),
                _ => continue,
            };
            out.extend(event.map_err(|e| invalid(&e))?);
            continue;
        }
        let mut words = rest.split(' ');
        let (Some(program), Some(verb)) = (words.next(), words.next()) else { continue };
        match verb {
            // Free text of a program.
            _ if program == "log:" => {}
            "invoke" => stack.push(program),
            "success" | "failed:" => {
                stack.pop();
            }
            _ => {}
        }
    }
    Ok(())
}

/// The code of the program error that failed a transaction, if it was one.
pub fn error_code(logs: &[String]) -> Option<u32> {
    logs.iter().find_map(|line| {
        let (program, rest) = line.strip_prefix("Program ")?.split_once(' ')?;
        let code = rest.strip_prefix("failed: custom program error: 0x").filter(|_| program != "log:")?;
        u32::from_str_radix(code, 16).ok()
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const PLACE: Place = Place { slot: 5, tx: 2 };

    fn trade_event(mayhem: bool, quote_mint: [u8; 32]) -> Vec<u8> {
        let mut b = TRADE_EVENT.to_vec();
        b.extend([1; 32]);
        b.extend(500_000_000u64.to_le_bytes());
        b.extend(7_000_000u64.to_le_bytes());
        b.push(1);
        b.extend([2; 32]);
        b.extend([0; TIMESTAMP]);
        b.extend(30_500_000_000u64.to_le_bytes());
        b.extend(1_066_000_000_000_000u64.to_le_bytes());
        b.extend([0; TRADE_BEFORE_NAME]);
        b.extend(3u32.to_le_bytes());
        b.extend(b"buy");
        b.push(mayhem as u8);
        b.extend([0; TRADE_FEES]);
        b.extend(1u32.to_le_bytes());
        b.extend([0; SHAREHOLDER]);
        b.extend(quote_mint);
        b.extend([0; 24]);
        b
    }

    fn create_event(mayhem: bool, virtual_sol: u64) -> Vec<u8> {
        let mut b = CREATE_EVENT.to_vec();
        for text in ["name", "SYM", "uri"] {
            b.extend((text.len() as u32).to_le_bytes());
            b.extend(text.as_bytes());
        }
        b.extend([1; 32]);
        b.extend([0; CREATE_BEFORE_CREATOR]);
        b.extend([3; 32]);
        b.extend([0; TIMESTAMP]);
        b.extend(1_073_000_000_000_000u64.to_le_bytes());
        b.extend(virtual_sol.to_le_bytes());
        b.extend(793_100_000_000_000u64.to_le_bytes());
        b.extend([0; TOTAL_SUPPLY]);
        b.extend([4; 32]);
        b.extend([mayhem as u8, 0]);
        b.extend([0; 40]);
        b
    }

    fn data(event: &[u8]) -> String {
        format!("Program data: {}", STANDARD.encode(event))
    }

    pub(crate) fn trade_logs() -> [String; 2] {
        [format!("Program {PROGRAM} invoke [1]"), data(&trade_event(false, QUOTE_SOL))]
    }

    fn decode(logs: &[String]) -> io::Result<Vec<Logged>> {
        let mut out = Vec::new();
        events(logs, PLACE, 1.0, &mut out)?;
        Ok(out)
    }

    fn logged(event: &[u8]) -> io::Result<Vec<Logged>> {
        decode(&[format!("Program {PROGRAM} invoke [1]"), data(event)])
    }

    #[test]
    fn only_events_logged_by_pump_are_taken() {
        let event = data(&trade_event(false, QUOTE_SOL));
        let logs = [
            &format!("Program {PROGRAM} invoke [1]"),
            "Program log: success",
            "Program Other111 invoke [2]",
            &event,
            "Program Other111 success",
            &event,
            &format!("Program {PROGRAM} success"),
            &event,
        ]
        .map(String::from);
        let trade = Trade {
            mint: Key([1; 32]),
            wallet: Key([2; 32]),
            buy: true,
            tokens: 7_000_000,
            sol: 500_000_000,
            reserves: Reserves { virtual_token: 1_066_000_000_000_000, virtual_sol: 30_500_000_000 },
            place: PLACE,
            time: 1.0,
        };
        assert_eq!(decode(&logs).unwrap(), [Logged::Trade(trade)]);
    }

    #[test]
    fn trades_of_mayhem_coins_and_of_other_quotes_are_skipped() {
        assert_eq!(logged(&trade_event(true, QUOTE_SOL)).unwrap(), []);
        assert_eq!(logged(&trade_event(false, [6; 32])).unwrap(), []);
    }

    #[test]
    fn only_a_standard_curve_is_created() {
        let coin = Coin { mint: Key([1; 32]), creator: Key([3; 32]), place: PLACE, time: 1.0 };
        let created = Logged::Created { coin, token_program: Key([4; 32]) };
        assert_eq!(logged(&create_event(false, 30_000_000_000)).unwrap(), [created]);
        assert_eq!(logged(&create_event(true, 30_000_000_000)).unwrap(), []);
        assert_eq!(logged(&create_event(false, 4_292_000_000)).unwrap(), []);
    }

    #[test]
    fn a_short_event_is_an_error() {
        assert!(logged(&trade_event(false, QUOTE_SOL)[..200]).is_err());
    }

    #[test]
    fn the_error_code_is_that_of_a_program_and_not_of_its_text() {
        let code = |line: &str| error_code(&["Program Other111 invoke [1]".to_string(), line.to_string()]);
        assert_eq!(code("Program Other111 failed: custom program error: 0x1772"), Some(6002));
        assert_eq!(code("Program log: failed: custom program error: 0x1772"), None);
        assert_eq!(code("Program Other111 failed: exceeded CUs meter at BPF instruction"), None);
    }
}
