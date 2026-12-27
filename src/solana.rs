//! Addresses, instructions and signed legacy transactions of Solana.

use std::collections::BTreeMap;
use std::io;

use curve25519_dalek::edwards::CompressedEdwardsY;
use ring::digest;
use ring::signature::Ed25519KeyPair;

use crate::key::Key;

pub const TOKEN: Key = key("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");
pub const TOKEN_2022: Key = key("TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb");
pub const SYSTEM: Key = key("11111111111111111111111111111111");
const ASSOCIATED_TOKEN: Key = key("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");
const COMPUTE_BUDGET: Key = key("ComputeBudget111111111111111111111111111111");

pub type Signature = [u8; 64];

/// The address of a base58 literal.
pub const fn key(address: &str) -> Key {
    Key(bs58::decode(address.as_bytes()).into_array_const_unwrap())
}

pub struct Keypair {
    pub public: Key,
    pair: Ed25519KeyPair,
}

impl Keypair {
    /// From base58 of the seed and the public key, 64 bytes, as wallets export them. Errors do
    /// not quote the secret.
    pub fn from_base58(secret: &str) -> io::Result<Self> {
        let invalid = |reason| io::Error::new(io::ErrorKind::InvalidInput, reason);
        let bytes = bs58::decode(secret).into_vec().map_err(|_| invalid("the wallet secret is not base58"))?;
        let (&[seed, public], []) = bytes.as_chunks() else {
            return Err(invalid("the wallet secret is not 64 bytes"));
        };
        let pair = Ed25519KeyPair::from_seed_and_public_key(&seed, &public)
            .map_err(|_| invalid("the public key of the wallet secret does not match its seed"))?;
        Ok(Self { public: Key(public), pair })
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Account {
    pub key: Key,
    pub writable: bool,
}

impl Account {
    pub fn read(key: Key) -> Self {
        Self { key, writable: false }
    }

    pub fn write(key: Key) -> Self {
        Self { key, writable: true }
    }
}

/// An account that has to sign is not marked: the payer of the transaction is its only signer.
#[derive(Clone, PartialEq, Debug)]
pub struct Instruction {
    pub program: Key,
    pub accounts: Vec<Account>,
    pub data: Vec<u8>,
}

/// The address a program derives from `seeds`: the first one off the curve.
pub fn pda(seeds: &[&[u8]], program: &Key) -> Key {
    (0..=u8::MAX)
        .rev()
        .find_map(|bump| {
            let bytes = [&seeds.concat()[..], &[bump], &program.0, b"ProgramDerivedAddress"].concat();
            let hash = digest::digest(&digest::SHA256, &bytes).as_ref().try_into().expect("SHA-256 is 32 bytes");
            CompressedEdwardsY(hash).decompress().is_none().then_some(Key(hash))
        })
        .expect("half of all hashes are off the curve")
}

/// The associated token account.
pub fn ata(owner: &Key, token_program: &Key, mint: &Key) -> Key {
    pda(&[&owner.0, &token_program.0, &mint.0], &ASSOCIATED_TOKEN)
}

/// `units` is the limit of compute units, `price` is micro-lamports per unit, `loaded` is the
/// limit of bytes in all the accounts and programs of the transaction.
pub fn compute_budget(units: u32, price: u64, loaded: u32) -> [Instruction; 3] {
    [[&[2][..], &units.to_le_bytes()], [&[3], &price.to_le_bytes()], [&[4], &loaded.to_le_bytes()]]
        .map(|data| Instruction { program: COMPUTE_BUDGET, accounts: Vec::new(), data: data.concat() })
}

/// Does nothing when the account exists.
pub fn create_ata(owner: Key, token_program: Key, mint: Key) -> Instruction {
    let accounts = vec![
        Account::write(owner),
        Account::write(ata(&owner, &token_program, &mint)),
        Account::read(owner),
        Account::read(mint),
        Account::read(SYSTEM),
        Account::read(token_program),
    ];
    Instruction { program: ASSOCIATED_TOKEN, accounts, data: vec![1] }
}

/// Returns the rent of an empty token account to its owner.
pub fn close_ata(owner: Key, token_program: Key, mint: Key) -> Instruction {
    let account = Account::write(ata(&owner, &token_program, &mint));
    Instruction {
        program: token_program,
        accounts: vec![account, Account::write(owner), Account::write(owner)],
        data: vec![9],
    }
}

/// Appends a length as Solana's `compact-u16`.
fn length(mut n: usize, out: &mut Vec<u8>) {
    while n > 0x7f {
        out.push(n as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

fn message(payer: Key, instructions: &[Instruction], blockhash: [u8; 32]) -> Vec<u8> {
    let mut writable = BTreeMap::from([(payer, true)]);
    for instruction in instructions {
        writable.entry(instruction.program).or_default();
        for account in &instruction.accounts {
            *writable.entry(account.key).or_default() |= account.writable;
        }
    }
    let mut accounts: Vec<_> = writable.into_iter().collect();
    accounts.sort_by_key(|&(key, writable)| (key != payer, !writable));

    // Signers, read-only signers, read-only accounts that do not sign.
    let mut out = vec![1, 0, accounts.iter().filter(|account| !account.1).count() as u8];
    length(accounts.len(), &mut out);
    out.extend(accounts.iter().flat_map(|account| account.0 .0));
    out.extend(blockhash);

    let index = |key| accounts.iter().position(|account| account.0 == key).expect("collected above") as u8;
    length(instructions.len(), &mut out);
    for instruction in instructions {
        out.push(index(instruction.program));
        length(instruction.accounts.len(), &mut out);
        out.extend(instruction.accounts.iter().map(|account| index(account.key)));
        length(instruction.data.len(), &mut out);
        out.extend(&instruction.data);
    }
    out
}

/// A legacy transaction with `payer` as its only signer, ready to send.
pub fn sign(payer: &Keypair, instructions: &[Instruction], blockhash: [u8; 32]) -> (Vec<u8>, Signature) {
    let message = message(payer.public, instructions, blockhash);
    let signature: Signature = payer.pair.sign(&message).as_ref().try_into().expect("an Ed25519 signature is 64 bytes");
    ([&[1], &signature[..], &message].concat(), signature)
}

#[cfg(test)]
pub(crate) mod tests {
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine;
    use ring::signature::{UnparsedPublicKey, ED25519};

    use super::*;

    /// The first test vector of RFC 8032.
    const SEED: [u8; 32] = [
        0x9d, 0x61, 0xb1, 0x9d, 0xef, 0xfd, 0x5a, 0x60, 0xba, 0x84, 0x4a, 0xf4, 0x92, 0xec, 0x2c, 0xc4, 0x44, 0x49,
        0xc5, 0x69, 0x7b, 0x32, 0x69, 0x19, 0x70, 0x3b, 0xac, 0x03, 0x1c, 0xae, 0x7f, 0x60,
    ];
    const PUBLIC: Key = key("FVen3X669xLzsi6N2V91DoiyzHzg1uAgqiT8jZ9nS96Z");

    fn secret(public: Key) -> String {
        bs58::encode([SEED, public.0].concat()).into_string()
    }

    pub(crate) fn keypair() -> Keypair {
        Keypair::from_base58(&secret(PUBLIC)).unwrap()
    }

    #[test]
    fn creating_a_token_account_matches_a_landed_message() {
        let owner = key("J4kCBqHSbv7wpAtXPbTLVu1ugeG9oNqoDjyaKzZg8ZeR");
        let mint = key("3BicBUHgpGgRcTqgfYu22R286YswnwKAD4Zacgpzpump");
        let [units, price, _] = compute_budget(75_000, 100_000, 0);
        let blockhash = key("3SMPkFrLRS8RE5Yyey9NkwFGmAowUewNUgdhRWTUo7Uu").0;
        let landed = concat!(
            "AQAFB/2MQi4KEamYbBjjPmClqYHH7f4rQWMwNe5gS9jwEW/CLiwW0ajHPMQ1Gy2yBaQQV/rL7CGfU0VKG8tuiXVq1jUAAAAAAAAA",
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAMGRm/lIRcy/+ytunLDm+e8jOW7xfcSayxDmzpAAAAABt324e51j94YQl285GzN2rYa",
            "/E2DuQ0n/r35KNihi/wgdjoEiTp6ki7r8Nr/i3y3VFUlQsb9Tl3/bqEf9urD/4yXJY9OJInxuz0QKRSODYMLWhOZ2v8QhASOe9jb",
            "6fhZJDXzmqSuIgB4/ygNVcwhkzfMW0Y234gRfd7Rb2FLoIoDAwAFAvgkAQADAAkDoIYBAAAAAAAGBgABAAUCBAEB",
        );
        let built = message(owner, &[units, price, create_ata(owner, TOKEN_2022, mint)], blockhash);
        assert_eq!(STANDARD.encode(built), landed);
    }

    #[test]
    fn closing_a_token_account_matches_a_landed_message() {
        let owner = key("ExyvkXREjahBKdkBccGKyxC2HuAM8NLdm7y7jR9ViJvF");
        let blockhash = key("2o3ikhuPt3J3Mhmv2VyCkLAbjnSrGhgK3n98vLaHeKAX").0;
        let landed = concat!(
            "AQABA89/Pea+SyRGrwYLckM707/E2GlaHSdy/sImZWiW6jOcznHU3BRLOellutycX2aSzpViLtJ2emnoeXTLpxIXBtsG3fbh7nWP",
            "3hhCXbzkbM3athr8TYO5DSf+vfko2KGL/BqnesKV78XB20sJTjvfMM2qJQYZA9bCK5XfxHMXUU9YAQIDAQAAAQk=",
        );
        let built = message(
            owner,
            &[close_ata(owner, TOKEN_2022, key("3q9FfM5YD2KwNUoci3qod5YukRi97zYUjQZrHCfjpump"))],
            blockhash,
        );
        assert_eq!(STANDARD.encode(built), landed);
    }

    #[test]
    fn a_compute_budget_matches_a_landed_one() {
        let data = compute_budget(49_466, 202_159, 13_107_200).map(|instruction| instruction.data);
        assert_eq!(data[0], b"\x02\x3a\xc1\x00\x00");
        assert_eq!(data[1], b"\x03\xaf\x15\x03\x00\x00\x00\x00\x00");
        assert_eq!(data[2], b"\x04\x00\x00\xc8\x00");
    }

    #[test]
    fn a_length_has_seven_bits_in_a_byte() {
        for (n, bytes) in [(0x7f, &[0x7f][..]), (0x80, &[0x80, 1]), (0x3fff, &[0xff, 0x7f]), (0x4000, &[0x80, 0x80, 1])]
        {
            let mut out = Vec::new();
            length(n, &mut out);
            assert_eq!(out, bytes);
        }
    }

    #[test]
    fn a_transaction_carries_the_signature_of_its_message() {
        let payer = keypair();
        assert_eq!(payer.public, PUBLIC);
        let (transaction, signature) = sign(&payer, &compute_budget(1, 2, 3), [7; 32]);
        assert_eq!(transaction[0], 1);
        assert_eq!(transaction[1..65], signature);
        assert_eq!(transaction[65..], message(PUBLIC, &compute_budget(1, 2, 3), [7; 32]));
        UnparsedPublicKey::new(&ED25519, PUBLIC.0).verify(&transaction[65..], &signature).unwrap();
    }

    #[test]
    fn a_wrong_secret_is_refused_and_not_quoted() {
        let mismatched = secret(TOKEN);
        let short = bs58::encode(SEED).into_string();
        for secret in [&mismatched, &short, "0OIl"] {
            let error = Keypair::from_base58(secret).err().unwrap();
            assert!(!error.to_string().contains(secret));
        }
    }
}
