//! Decoding of MagicBlock's Pyth Lazer price accounts for any listed market.
//!
//! Replaces PaperAcid's use of `acidpump_er::oracle`, which hard-codes four
//! markets, 134-byte accounts and an 8-decimal price. Two layouts share the
//! same offsets (134 bytes, and 144 bytes with 10 trailing bytes):
//! discriminator 0..8, write authority 8..40, verification level at 40 (must
//! be 1), the account's own key 41..73, raw price i64 73..81, a "decimals"
//! i32 at 89..93 (unreliable, never read), publish time i64 93..101 and the
//! posted slot u64 125..133. The exponent comes from the registry entry.
use crate::state::{Fault, Market};
use crate::ORACLE_PROGRAM;
use anchor_lang::prelude::*;

pub const ORACLE_DISCRIMINATOR: [u8; 8] = acidpump_er::oracle::ORACLE_DISCRIMINATOR;
/// Trading feed age limit in seconds (same as the shared module).
pub const MAX_ORACLE_AGE: i64 = acidpump_er::oracle::MAX_ORACLE_AGE;
/// Publish times up to this many seconds ahead of the clock are accepted.
pub const MAX_CLOCK_SKEW: i64 = 2;
pub const LAYOUT_LEN: usize = 134;
pub const LAYOUT_LEN_PADDED: usize = 144;
/// Largest normalised price (1e6 USD at the 1e12 PX scale).
pub const MAX_PRICE: u64 = 1_000_000_000_000_000_000;
/// The PX scale has 12 decimals.
const PX_DECIMALS: u8 = 12;

/// A fresh feed reading: the raw integer price and the same price on the PX scale.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Quote {
    pub raw: u64,
    pub price: u64,
}

/// ASCII decimal digits of `n` (the Lazer id as the PDA seed spells it).
pub fn decimal(n: u32, buf: &mut [u8; 10]) -> &[u8] {
    let mut n = n;
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    &buf[i..]
}

/// The oracle PDA of a Pyth Lazer id: `["price_feed", "pyth-lazer", "<id>"]`.
pub fn feed_address(lazer_id: u32) -> Pubkey {
    let mut buf = [0u8; 10];
    let id = decimal(lazer_id, &mut buf);
    Pubkey::find_program_address(&[b"price_feed", b"pyth-lazer", id], &ORACLE_PROGRAM).0
}

/// `raw * 10^(12 - exponent)` with checked math, within `1..=MAX_PRICE`.
pub fn scale(raw: u64, exponent: u8) -> Result<u64> {
    require!(exponent <= PX_DECIMALS, Fault::Market);
    let factor = 10u64.pow((PX_DECIMALS - exponent) as u32);
    let price = raw.checked_mul(factor).ok_or(Fault::Oracle)?;
    require!((1..=MAX_PRICE).contains(&price), Fault::Oracle);
    Ok(price)
}

/// Strict decode of a feed account for `market`, accepting a publish time at
/// most `max_age` seconds old.
pub fn decode(key: &Pubkey, owner: &Pubkey, data: &[u8], market: &Market, now: i64, slot: u64, max_age: i64) -> Result<Quote> {
    require_keys_eq!(*owner, ORACLE_PROGRAM, Fault::Binding);
    require_keys_eq!(*key, market.feed, Fault::Binding);
    require!(data.len() == LAYOUT_LEN || data.len() == LAYOUT_LEN_PADDED, Fault::Binding);
    require!(data[..8] == ORACLE_DISCRIMINATOR && data[40] == 1 && data[41..73] == key.to_bytes(), Fault::Binding);
    let read8 = |at: usize| -> [u8; 8] { data[at..at + 8].try_into().unwrap() };
    let raw = i64::from_le_bytes(read8(73));
    let publish_time = i64::from_le_bytes(read8(93));
    let posted_slot = u64::from_le_bytes(read8(125));
    require!(raw > 0 && posted_slot > 0 && posted_slot <= slot, Fault::Oracle);
    require!(
        publish_time > 0
            && publish_time <= now.saturating_add(MAX_CLOCK_SKEW)
            && now.saturating_sub(publish_time) <= max_age,
        Fault::Oracle
    );
    let raw = raw as u64;
    Ok(Quote { raw, price: scale(raw, market.exponent)? })
}

/// Reads a trading price (at most `MAX_ORACLE_AGE` old) for `market`.
pub fn read_feed(account: &AccountInfo, market: &Market, now: i64, slot: u64) -> Result<Quote> {
    read_feed_within(account, market, now, slot, MAX_ORACLE_AGE)
}

pub fn read_feed_within(account: &AccountInfo, market: &Market, now: i64, slot: u64, max_age: i64) -> Result<Quote> {
    require!(!account.executable, Fault::Binding);
    decode(account.key, account.owner, &account.try_borrow_data()?, market, now, slot, max_age)
}
