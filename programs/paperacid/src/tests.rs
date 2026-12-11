//! Host unit tests for the pure logic and the account-order contracts.
use crate::logic::*;
use crate::logic::set_market;
use crate::oracle::{self, Quote};
use crate::state::*;
use crate::*;
use acidpump_er::oracle as shared_oracle;
use acidpump_er::{economics, math};
use anchor_lang::{Discriminator, InstructionData, ToAccountMetas};

const USD: u64 = 1_000_000;
const SOL_LAMPORTS: u64 = 1_000_000_000;

fn px(usd: u64) -> u64 {
    usd * math::PX as u64
}

fn limits() -> Limits {
    Limits { paused: false, min_entry_usd: USD, max_leverage: 100 }
}

fn book() -> Book {
    Book::default()
}

fn zeroed_markets() -> Box<Markets> {
    Box::new(bytemuck::Zeroable::zeroed())
}

/// The four launch markets as `add_markets` lists them (exponent 8).
fn registry() -> Box<Markets> {
    let mut m: Box<Markets> = zeroed_markets();
    for (i, lazer_id) in LAUNCH_LAZER_IDS.into_iter().enumerate() {
        let new = NewMarket { lazer_id, exponent: 8, max_leverage: 0, oi_cap: 0 };
        assert_eq!(add_market(&mut m, &new, FEEDS[i], 1_000_000).unwrap(), i as u8);
    }
    m
}

/// A quote from an 8-decimal feed at a PX-scale price.
fn q(price: u64) -> Quote {
    Quote { raw: price / 10_000, price }
}

/// A pool at one to one with USDC to spare, for tests that are not about the
/// pool: there a USDPR share is worth exactly one USDC atom.
fn spare_pool() -> Box<Ledger> {
    let mut p: Box<Ledger> = Box::new(bytemuck::Zeroable::zeroed());
    p.usdp_index = SCALE as u64;
    p.usdp_shares = 1 << 50;
    p.usdp_locked = 1 << 50;
    p.pool_usdc = 1 << 50;
    // With redemptions queued a loss raises no index (see `pool_allocate`).
    p.debt = 1;
    p
}

fn open_px(
    t: &mut Trader,
    m: &mut Markets,
    l: &Limits,
    r: &OpenRequest,
    price: u64,
    _unused: Option<u64>,
    now: i64,
) -> anchor_lang::Result<usize> {
    open_position(t, m, l, r, q(price), &mut spare_pool(), now)
}

/// `logic::finalize` against a spare pool (this name shadows the imported one).
#[allow(clippy::too_many_arguments)]
fn finalize(
    t: &mut Trader,
    b: &mut Book,
    m: &mut Markets,
    index: usize,
    price: u64,
    reason: u8,
    _unused: Option<u64>,
    now: i64,
) -> anchor_lang::Result<Closed> {
    crate::logic::finalize(t, b, m, index, price, reason, &mut spare_pool(), now)
}

fn owner(n: u8) -> Pubkey {
    Pubkey::new_from_array([n; 32])
}

fn trader(usdc: u64, sol: u64) -> Trader {
    let mut t = Trader {
        owner: owner(7),
        usdc_credited: usdc,
        usdc_available: usdc,
        usdp_credited: sol,
        usdp_available: sol,
        layout: SETTLE_LAYOUT,
        ..Trader::default()
    };
    t.committed_fingerprint = fingerprint(&t);
    t
}

fn usdc_request(long: bool, margin_usd: u64, leverage: u16) -> OpenRequest {
    OpenRequest { market: 0, long, leverage, collateral: USDC, margin: margin_usd * USD, ..OpenRequest::default() }
}

fn margins_in_use(t: &Trader, collateral: u8) -> u64 {
    t.slots.iter().filter(|s| s.state == SLOT_OPEN && s.collateral == collateral).map(|s| s.margin).sum()
}

/// ER invariants at an index of one, where shares are atoms. USDC: free
/// balance + margins in use + margins swapped at a close + provided +
/// withdrawn == credited + redeemed. USDPR: free balance + margins in use +
/// lost + withdrawn == credited + swapped margins + provided + profits -
/// redeemed.
fn assert_er_invariant(t: &Trader) {
    assert_eq!(
        t.usdc_available + margins_in_use(t, USDC) + t.usdc_swapped + t.usdc_provided + t.usdc_withdrawn,
        t.usdc_credited + t.usdc_redeemed,
        "usdc"
    );
    assert_eq!(
        t.usdp_available + margins_in_use(t, USDPR) + t.usdp_lost + t.usdp_withdrawn + t.usdc_redeemed + t.usdc_queued,
        t.usdp_credited + t.usdc_swapped + t.usdc_provided + t.usdp_won,
        "usdp"
    );
}

fn snapshot(t: &Trader) -> TraderSnapshot {
    let mut data = Vec::new();
    t.try_serialize(&mut data).unwrap();
    TraderSnapshot::decode(&data).unwrap()
}

fn debug<T: std::fmt::Debug>(value: &T) -> String {
    format!("{value:?}")
}

// =====================================================================
// identity and constants
// =====================================================================

/// Each build is one cluster's program: its own address, that cluster's
/// MagicBlock validator, and never the SDICE program.
#[test]
fn each_build_is_one_clusters_program() {
    let (id, validator) = if cfg!(feature = "mainnet") {
        ("F4nzhG7BwcRgqc4ZrGc1sEREcQWQpwR3CNBsV5GEkbB1", "MUS3hc9TCw4cGC12vHNoYcCGzJG1txjgQLZWVoeNHNd")
    } else {
        ("DM7KdQuETRhMt3CVRGJxVEcF3KM6Sg7HeZvZC9zW41w4", "MAS1Dt9qreoRMQ14YQuhg8UTZMMzDdKhmkZMECCzk57")
    };
    assert_eq!((ID.to_string().as_str(), VALIDATOR.to_string().as_str()), (id, validator));
    assert_ne!(ID, SDICE_PROGRAM);
    assert_eq!(SDICE_PROGRAM.to_string(), "7YWUnPaP5tQjJTC5kZu235P5Qix2VpoJk5rTMgkXeCw7");
    assert_eq!(MAGIC_FEE_VAULT, Pubkey::find_program_address(&[b"magic-fee-vault", VALIDATOR.as_ref()], &DLP).0);
    #[cfg(feature = "mainnet")]
    assert_eq!(USDC_MINT.to_string(), "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v");
}

#[test]
fn compile_time_addresses_match_runtime_derivation() {
    let find = |seeds: &[&[u8]]| Pubkey::find_program_address(seeds, &ID).0;
    assert_eq!(CONFIG_ADDRESS, find(&[b"config"]));
    assert_eq!(USDC_VAULT_ADDRESS, find(&[b"usdc-vault"]));
    assert_eq!(SOL_VAULT_ADDRESS, find(&[b"sol-vault"]));
    assert_eq!(BOOK_ADDRESS, find(&[b"book"]));
    assert_eq!(MARKETS_ADDRESS, find(&[b"markets"]));
    assert_eq!(MARKETS_BUFFER_ADDRESS, find(&[b"buffer", MARKETS_ADDRESS.as_ref()]));
    assert_eq!(
        MARKETS_BUFFER_ADDRESS,
        ephemeral_rollups_sdk::pda::delegate_buffer_pda_from_delegated_account_and_owner_program(&MARKETS_ADDRESS, &ID)
    );
    for market in 0..4u16 {
        let feed = shared_oracle::feed_address(market).unwrap();
        assert_eq!(FEEDS[market as usize], feed);
        assert_eq!(oracle::feed_address(LAUNCH_LAZER_IDS[market as usize]), feed);
    }
    assert_eq!(FEEDS[2].to_string(), "ENYwebBThHzmzwPLAQvCucUTsjyfBSZdD9ViXksS4jPu");
    assert_eq!(SOL_FEED, FEEDS[SOL_MARKET as usize]);
    // Feeds seen live on devnet-as (2026-12-01): a memecoin and a 144-byte stock.
    assert_eq!(oracle::feed_address(74).to_string(), "7NjJmTaoURj12pD8z7CGHwEqvZEhZuRm5WeEWbFYWZPs");
    assert_eq!(oracle::feed_address(1435).to_string(), "8L7ccCxTBZaLsMMdhAod5fFnpdEWGSDPW4y1td7y3y8N");
    assert_eq!(MAGIC_FEE_VAULT, ephemeral_rollups_sdk::pda::magic_fee_vault_pda_from_validator(&VALIDATOR));
    assert_eq!(EPHEMERAL_VAULT, ephemeral_rollups_sdk::consts::EPHEMERAL_VAULT_ID);
    assert_eq!(HYDRA_ER.to_bytes(), hydra_api::ephemeral::ID.to_bytes());
    // The pool token and the Metaplex record that names it.
    assert_eq!(USDPR_MINT, find(&[b"usdp"]));
    assert_eq!(TOKEN_METADATA.to_string(), "metaqbxxUerdq28cj1RbAWkYQm3ybzjb6a8bt518x1s");
    assert_eq!(
        USDPR_METADATA,
        Pubkey::find_program_address(&[b"metadata", TOKEN_METADATA.as_ref(), USDPR_MINT.as_ref()], &TOKEN_METADATA).0
    );
}

#[test]
fn array_lengths_match_constants() {
    let t = Trader::default();
    assert_eq!(t.slots.len(), MAX_SLOTS);
    assert_eq!(Custody::default().reserved_claims.len(), BASE_CLAIMS);
    let b = Book::default();
    assert_eq!(b.recent.len(), RECENT);
    assert_eq!(b.leaders.len(), LEADERS);
    assert_eq!(b.oi_cap.len(), LEGACY_BOOK_MARKETS);
    let m = registry();
    assert_eq!(m.entries.len(), MAX_MARKETS);
    assert_eq!(std::mem::size_of::<Market>(), 64);
    assert_eq!(Markets::SPACE, 16_400);
    assert!(Markets::SPACE > MAX_ACCOUNT_GROWTH && Markets::SPACE <= 2 * MAX_ACCOUNT_GROWTH, "init + one extend");
    assert_eq!(MAX_MARKETS - 1, u8::MAX as usize, "every u8 market index has an entry");
}

/// Account layouts the in-place upgrade must keep byte-identical.
#[test]
fn upgrade_keeps_existing_account_layouts() {
    assert_eq!(8 + Trader::INIT_SPACE, 1_078);
    assert_eq!(8 + Custody::INIT_SPACE, 577);
    assert_eq!(8 + Config::INIT_SPACE, 358);
    assert_eq!(8 + std::mem::size_of::<Book>(), 2_680);
    // Registry account offsets: count u16 at 8, bump at 10, entries from 16
    // (64 bytes each, lazer_id at +56).
    let mut m: Box<Markets> = zeroed_markets();
    m.count = 0x0201;
    m.bump = 0xfe;
    m.entries[0].lazer_id = 0x0605_0403;
    let bytes = bytemuck::bytes_of(&*m);
    assert_eq!((bytes[0], bytes[1], bytes[2]), (0x01, 0x02, 0xfe));
    assert_eq!(bytes[8 + 56..8 + 60], [0x03, 0x04, 0x05, 0x06]);
    assert_eq!(Markets::DISCRIMINATOR.len(), 8);
}

// =====================================================================
// triggers
// =====================================================================

fn open_slot(long: bool) -> Slot {
    let entry = px(100);
    let bust = math::bust(entry, 100, long).unwrap();
    let (stop, take) = thresholds(entry, bust, long, 50, 100).unwrap();
    Slot { state: SLOT_OPEN, long, entry, bust, stop, take, opened_at: 100, leverage: 100, ..Slot::default() }
}

#[test]
fn trigger_direction_hold_and_liquidation_priority() {
    for long in [true, false] {
        let s = open_slot(long);
        assert_eq!(trigger_reason(&s, s.entry, 110), 0);
        assert_eq!(trigger_reason(&s, s.stop, 104), 0, "hold blocks the stop");
        assert_eq!(trigger_reason(&s, s.stop, 105), REASON_STOP);
        assert_eq!(trigger_reason(&s, s.take, 105), REASON_TAKE);
        assert_eq!(trigger_reason(&s, s.bust, 101), REASON_LIQUIDATION, "liquidation ignores the hold");
    }
}

#[test]
fn thresholds_optional_and_invalid_stop() {
    let entry = px(100);
    for long in [true, false] {
        let bust = math::bust(entry, 100, long).unwrap();
        assert_eq!(thresholds(entry, bust, long, 0, 0).unwrap(), (0, 0));
        assert!(thresholds(entry, bust, long, 100, 100).is_err(), "stop at bust");
        assert!(thresholds(entry, bust, long, 101, 100).is_err(), "stop past bust");
        assert!(thresholds(entry, bust, long, 10_001, 0).is_err());
        assert!(thresholds(entry, bust, long, 0, 50_001).is_err());
    }
    assert!(thresholds(entry, entry + entry / 100, false, 50, 10_000).is_err(), "short take at zero");
    let bust = math::bust(entry, 10, true).unwrap();
    assert_eq!(thresholds(entry, bust, true, 500, 1_000).unwrap(), (px(95), px(110)));
}

// =====================================================================
// open: validation and capacity
// =====================================================================

#[test]
fn open_fills_slot_debits_and_adds_open_interest() {
    let mut t = trader(1_000 * USD, 0);
    let mut m = registry();
    let i = open_px(&mut t, &mut m, &limits(), &usdc_request(true, 100, 10), px(100), None, 50).unwrap();
    let s = t.slots[i];
    assert_eq!((s.state, s.margin, s.entry_usd, s.entry, s.opened_at, s.nonce), (SLOT_OPEN, 100 * USD, 100 * USD, px(100), 50, 1));
    assert_eq!(s.bust, math::bust(px(100), 10, true).unwrap());
    assert_eq!(t.usdc_available, 900 * USD);
    assert_eq!(m.entries[0].oi_long, 1_000 * USD);
    assert_eq!((m.entries[1].oi_long, m.entries[0].oi_short), (0, 0), "only the slot's market and side");
    assert_er_invariant(&t);
}

#[test]
fn open_rejects_invalid_requests() {
    let mut m = registry();
    let l = limits();
    let open = |t: &mut Trader, m: &mut Markets, l: &Limits, r: &OpenRequest, p: u64| open_px(t, m, l, r, p, None, 0);

    let paused = Limits { paused: true, ..l };
    assert!(open(&mut trader(1_000 * USD, 0), &mut m, &paused, &usdc_request(true, 10, 2), px(100)).is_err());
    assert!(open(&mut trader(1_000 * USD, 0), &mut m, &l, &usdc_request(true, 10, 0), px(100)).is_err(), "leverage 0");
    assert!(open(&mut trader(1_000 * USD, 0), &mut m, &l, &usdc_request(true, 10, 101), px(100)).is_err(), "over max");
    let tiny = OpenRequest { margin: USD / 2, ..usdc_request(true, 0, 2) };
    assert!(open(&mut trader(1_000 * USD, 0), &mut m, &l, &tiny, px(100)).is_err(), "below min");
    // No fixed maximum bet: the size is limited by the pool alone (a_position_is_at_most_ten_times_the_pool).
    assert!(open(&mut trader(5_000 * USD, 0), &mut registry(), &l, &usdc_request(true, 1_001, 2), px(100)).is_ok(), "no fixed maximum");
    assert!(open(&mut trader(5 * USD, 0), &mut m, &l, &usdc_request(true, 10, 2), px(100)).is_err(), "funds");
    let bad_market = OpenRequest { market: 4, ..usdc_request(true, 10, 2) };
    assert!(open(&mut trader(1_000 * USD, 0), &mut m, &l, &bad_market, px(100)).is_err(), "not listed");
    let bad_collateral = OpenRequest { collateral: 2, ..usdc_request(true, 10, 2) };
    assert!(open(&mut trader(1_000 * USD, 0), &mut m, &l, &bad_collateral, px(100)).is_err());

    let long_limit = OpenRequest { limit_price: px(99), ..usdc_request(true, 10, 2) };
    assert!(open(&mut trader(1_000 * USD, 0), &mut m, &l, &long_limit, px(100)).is_err(), "long above limit");
    assert!(open(&mut trader(1_000 * USD, 0), &mut m, &l, &long_limit, px(99)).is_ok());
    let short_limit = OpenRequest { limit_price: px(101), ..usdc_request(false, 10, 2) };
    assert!(open(&mut trader(1_000 * USD, 0), &mut m, &l, &short_limit, px(100)).is_err(), "short below limit");
    assert!(open(&mut trader(1_000 * USD, 0), &mut m, &l, &short_limit, px(101)).is_ok());

    // Only USDC and USDPR are collateral: anything else is refused.
    let sol = OpenRequest { collateral: 2, margin: 100 * USD, ..usdc_request(true, 0, 2) };
    for sol_price in [None, Some(px(150))] {
        let mut t = trader(1_000 * USD, 10 * SOL_LAMPORTS);
        let before = (debug(&t), m.entries[0]);
        let err = open_px(&mut t, &mut m, &l, &sol, px(100), sol_price, 0).unwrap_err();
        assert_eq!(err, Fault::Collateral.into());
        assert_eq!((debug(&t), m.entries[0]), before, "refusal changes nothing");
    }
    let err = open(&mut trader(1_000 * USD, 0), &mut m, &l, &bad_collateral, px(100)).unwrap_err();
    assert_eq!(err, Fault::Collateral.into());
}

#[test]
fn a_position_is_at_most_ten_times_the_pool() {
    let (mut m, l) = (registry(), limits());
    // 100 USDC in the pool: one position can be 1,000 of leveraged total.
    let mut p = pool_with(100 * USD, 100 * USD);
    assert_eq!(position_cap(&p), 1_000 * USD);
    let mut t = trader(100_000 * USD, 0);
    // One dollar of margin or one step of leverage over the line is refused, and nothing changes.
    for (margin, leverage) in [(11, 100), (10, 101), (101, 10), (1_001, 1), (50_000, 1)] {
        let wide = Limits { max_leverage: 1000, ..l };
        let (before, oi) = (t.usdc_available, m.entries[0].oi_long);
        let err = open_position(&mut t, &mut m, &wide, &usdc_request(true, margin, leverage), q(px(100)), &mut p, 0).unwrap_err();
        assert_eq!(err, Fault::PoolLimit.into(), "{margin} at {leverage}x");
        assert_eq!((t.usdc_available, m.entries[0].oi_long, t.nonce), (before, oi, 0));
    }
    // Exactly at the line it opens, whatever the mix of margin and leverage: there is no fixed maximum bet.
    open_position(&mut t, &mut m, &l, &usdc_request(true, 10, 100), q(px(100)), &mut p, 0).unwrap();
    open_position(&mut t, &mut m, &l, &usdc_request(false, 100, 10), q(px(100)), &mut p, 0).unwrap();
    open_position(&mut t, &mut m, &l, &usdc_request(true, 1_000, 1), q(px(100)), &mut p, 0).unwrap();
    // Each position is measured on its own: a fourth one of full size is still allowed.
    open_position(&mut t, &mut m, &l, &usdc_request(false, 20, 50), q(px(100)), &mut p, 0).unwrap();

    // The line moves with the pool, both ways.
    let mut t = trader(100_000 * USD, 0);
    p.pool_usdc = 250 * USD;
    open_position(&mut t, &mut m, &l, &usdc_request(true, 25, 100), q(px(100)), &mut p, 0).unwrap();
    p.pool_usdc = 249 * USD;
    assert_eq!(open_position(&mut t, &mut m, &l, &usdc_request(true, 25, 100), q(px(100)), &mut p, 0).unwrap_err(), Fault::PoolLimit.into());
    // An empty pool takes no bets, not even the minimum.
    p.pool_usdc = 0;
    assert_eq!(open_position(&mut t, &mut m, &l, &usdc_request(true, 1, 1), q(px(100)), &mut p, 0).unwrap_err(), Fault::PoolLimit.into());
    // The minimum entry is unchanged.
    p.pool_usdc = 1_000 * USD;
    let below = OpenRequest { margin: USD - 1, ..usdc_request(true, 1, 1) };
    assert_eq!(open_position(&mut t, &mut m, &l, &below, q(px(100)), &mut p, 0).unwrap_err(), Fault::Amount.into());
}

#[test]
fn open_interest_cap_per_side() {
    let mut t = trader(1_000 * USD, 0);
    let mut m = registry();
    m.entries[0].oi_cap = 1_500 * USD;
    open_px(&mut t, &mut m, &limits(), &usdc_request(true, 100, 10), px(100), None, 0).unwrap();
    assert!(open_px(&mut t, &mut m, &limits(), &usdc_request(true, 60, 10), px(100), None, 0).is_err());
    open_px(&mut t, &mut m, &limits(), &usdc_request(true, 50, 10), px(100), None, 0).unwrap();
    open_px(&mut t, &mut m, &limits(), &usdc_request(false, 100, 10), px(100), None, 0).unwrap();
    assert_eq!((m.entries[0].oi_long, m.entries[0].oi_short), (1_500 * USD, 1_000 * USD));
}

#[test]
fn slots_are_the_only_open_limit_and_winnings_can_be_staked_again() {
    let mut b = book();
    let mut m = registry();
    let mut t = trader(10_000 * USD, 0);
    for _ in 0..MAX_SLOTS {
        open_px(&mut t, &mut m, &limits(), &usdc_request(true, 10, 10), px(100), None, 0).unwrap();
    }
    assert!(open_px(&mut t, &mut m, &limits(), &usdc_request(true, 10, 10), px(100), None, 0).is_err());
    // Every slot can win: nothing has to be settled between closes.
    for i in 0..MAX_SLOTS {
        assert!(finalize(&mut t, &mut b, &mut m, i, px(120), REASON_TAKE, None, 10).unwrap().profit > 0);
    }
    assert_eq!(t.wins as usize, MAX_SLOTS);
    assert_er_invariant(&t);

    // A win is spendable at once, as USDPR: stake the margin and the profit again.
    let mut t = trader(100 * USD, 0);
    let i = open_px(&mut t, &mut m, &limits(), &usdc_request(true, 100, 10), px(100), None, 20).unwrap();
    assert_eq!(t.usdc_available, 0);
    let profit = finalize(&mut t, &mut b, &mut m, i, px(110), REASON_TAKE, None, 30).unwrap().profit;
    assert_eq!((t.usdc_available, t.usdp_available, t.usdp_won), (0, 100 * USD + profit, profit));
    let stake_all = OpenRequest { margin: 100 * USD + profit, collateral: USDPR, ..usdc_request(true, 0, 10) };
    let j = open_px(&mut t, &mut m, &limits(), &stake_all, px(100), None, 40).unwrap();
    assert_eq!(t.usdp_available, 0);
    // Losing it all burns exactly the USDPR the win minted.
    finalize(&mut t, &mut b, &mut m, j, 1, REASON_LIQUIDATION, None, 41).unwrap();
    assert_eq!((t.usdp_lost, t.usdp_available), (100 * USD + profit, 0));
    assert_er_invariant(&t);
}

#[test]
fn set_triggers_recomputes_from_entry() {
    let mut t = trader(1_000 * USD, 0);
    let mut m = registry();
    let i = open_px(&mut t, &mut m, &limits(), &usdc_request(true, 100, 10), px(100), None, 0).unwrap();
    set_slot_triggers(&mut t, i, 500, 1_000).unwrap();
    assert_eq!((t.slots[i].stop, t.slots[i].take), (px(95), px(110)));
    assert!(set_slot_triggers(&mut t, i, 1_000, 0).is_err(), "stop at bust");
    assert!(set_slot_triggers(&mut t, 3, 0, 0).is_err(), "free slot");
}

// =====================================================================
// finalize
// =====================================================================

#[test]
fn exits_ignore_pause_caps_and_limits() {
    let mut b = book();
    let mut m = registry();
    let mut t = trader(1_000 * USD, 0);
    let i = open_px(&mut t, &mut m, &limits(), &usdc_request(true, 100, 10), px(100), None, 0).unwrap();
    let j = open_px(&mut t, &mut m, &limits(), &usdc_request(false, 100, 10), px(100), None, 0).unwrap();
    m.entries[0].oi_cap = 1;
    // finalize takes no limits: pause / caps cannot block an exit ...
    finalize(&mut t, &mut b, &mut m, i, px(105), REASON_MANUAL, None, 10).unwrap();
    assert_eq!(m.entries[0].oi_long, 0);
    // ... nor does a delisting (OPEN cleared): exits only need LISTED.
    set_market(&mut m, 0, MARKET_LISTED, 0, 0).unwrap();
    assert!(tradable_market(&m, 0).is_err());
    assert_eq!(listed_market(&m, 0).unwrap().lazer_id, 1);
    let closed = finalize(&mut t, &mut b, &mut m, j, px(105), REASON_MANUAL, None, 10).unwrap();
    assert_eq!((closed.lazer_id, m.entries[0].oi_short), (1, 0));
    // Decrements saturate: registry OI started at zero for pre-upgrade positions.
    t.slots[0] = Slot { state: SLOT_OPEN, margin: USD, entry_usd: USD, entry: px(100), leverage: 2, long: true, ..open_slot(true) };
    finalize(&mut t, &mut b, &mut m, 0, px(100), REASON_MANUAL, None, 200).unwrap();
    assert_eq!(m.entries[0].oi_long, 0);
}

// =====================================================================
// sync, withdrawals, fingerprint
// =====================================================================

#[test]
fn sync_credits_deposits_once() {
    let mut t = trader(0, 0);
    let custody = Custody { usdc_deposited: 100 * USD, usdp_deposited: SOL_LAMPORTS, ..Custody::default() };
    sync_trader(&mut t, &custody);
    sync_trader(&mut t, &custody);
    assert_eq!((t.usdc_available, t.usdc_credited, t.usdp_available, t.usdp_credited), (100 * USD, 100 * USD, SOL_LAMPORTS, SOL_LAMPORTS));

    // A stale (lower) custody clone never debits.
    sync_trader(&mut t, &Custody::default());
    assert_eq!(t.usdc_available, 100 * USD);
    // A deposit is no result: nothing to settle.
    assert!(!unsettled(&t));
}

#[test]
fn withdrawal_moves_available_to_the_cumulative_counter() {
    let mut t = trader(100 * USD, SOL_LAMPORTS);
    record_withdrawal(&mut t, USDC, 40 * USD).unwrap();
    record_withdrawal(&mut t, USDPR, SOL_LAMPORTS).unwrap();
    assert_eq!((t.usdc_available, t.usdc_withdrawn, t.usdp_available, t.usdp_withdrawn), (60 * USD, 40 * USD, 0, SOL_LAMPORTS));
    assert!(record_withdrawal(&mut t, USDC, 61 * USD).is_err());
    assert!(record_withdrawal(&mut t, 2, 1).is_err());
    assert!(record_withdrawal(&mut t, USDC, 0).is_err());
    assert_er_invariant(&t);
}

#[test]
fn fingerprint_tracks_what_left_for_the_wallet_and_nothing_else() {
    let base = trader(100, 100);
    let fp = fingerprint(&base);
    assert_eq!(fp, fingerprint(&base.clone()));
    let mutations: [fn(&mut Trader); 3] =
        [|t| t.usdc_withdrawn += 1, |t| t.usdp_withdrawn += 1, |t| t.usdp_withdrawn += 1 << 40];
    for mutate in mutations {
        let mut t = base.clone();
        mutate(&mut t);
        assert_ne!(fingerprint(&t), fp);
        assert!(unsettled(&t));
    }
    // Swapping the two counters is a different state.
    let (mut a, mut b) = (base.clone(), base.clone());
    (a.usdc_withdrawn, b.usdp_withdrawn) = (1, 1);
    assert_ne!(fingerprint(&a), fingerprint(&b));
    // Results are final on the rollup: neither they nor anything else base
    // is not told about change it.
    let mut c = base.clone();
    (c.dividends, c.usdp_lost, c.usdc_swapped, c.usdp_won) = (1, 2, 3, 4);
    (c.usdc_provided, c.usdc_redeemed, c.usdc_queued) = (5, 6, 7);
    c.usdc_available += 5;
    c.nonce += 1;
    c.commits += 1;
    c.dirty_since = 9;
    c.last_activity_ts = 9;
    c.dividend_index = 9;
    assert_eq!(fingerprint(&c), fp);
    assert!(!unsettled(&c));
}

/// The site computes the same digest to tell whether results are unsettled
/// (`paperacid/math.ts` `fingerprint`; `math.test.ts` pins these two values).
#[test]
fn fingerprint_matches_the_site() {
    let mut t = trader(0, 0);
    (t.usdc_withdrawn, t.usdp_withdrawn) = (3, 2);
    assert_eq!(fingerprint(&t), 0x1510019d43adc62a);
}

// =====================================================================
// leaders
// =====================================================================

#[test]
fn leaders_sorted_deduped_and_bounded() {
    let mut leaders = [Leader::default(); LEADERS];
    update_leaders(&mut leaders, owner(1), 10, 1);
    update_leaders(&mut leaders, owner(2), 30, 1);
    update_leaders(&mut leaders, owner(3), -5, 1);
    let order: Vec<_> = leaders.iter().take(3).map(|l| (l.owner, l.realized_pnl_usd)).collect();
    assert_eq!(order, vec![(owner(2), 30), (owner(1), 10), (owner(3), -5)]);

    // Same owner replaces its entry and moves.
    update_leaders(&mut leaders, owner(3), 50, 2);
    update_leaders(&mut leaders, owner(2), 0, 2);
    let order: Vec<_> = leaders.iter().take(4).map(|l| (l.owner, l.realized_pnl_usd, l.trades)).collect();
    assert_eq!(order, vec![(owner(3), 50, 2), (owner(1), 10, 1), (owner(2), 0, 2), (Pubkey::default(), 0, 0)]);

    // Fill the board; a worse entry is dropped, a better one evicts the last.
    for n in 10..20u8 {
        update_leaders(&mut leaders, owner(n), 100 + n as i64, 1);
    }
    assert!(leaders.iter().all(|l| l.owner != Pubkey::default()));
    let last = leaders[LEADERS - 1];
    update_leaders(&mut leaders, owner(99), last.realized_pnl_usd - 1, 1);
    assert!(leaders.iter().all(|l| l.owner != owner(99)));
    update_leaders(&mut leaders, owner(98), 1_000, 1);
    assert_eq!(leaders[0].owner, owner(98));
    assert!(leaders.iter().all(|l| l.owner != last.owner));
    assert!(leaders.windows(2).all(|w| w[0].realized_pnl_usd >= w[1].realized_pnl_usd));
    let mut owners: Vec<_> = leaders.iter().map(|l| l.owner).collect();
    owners.sort();
    owners.dedup();
    assert_eq!(owners.len(), LEADERS);
}

// =====================================================================
// The pool, on the rollup: closes, provide, redeem, the queue, the index
// =====================================================================

/// An empty pool with USDPR at one to one.
fn empty_pool() -> Box<Ledger> {
    let mut p: Box<Ledger> = Box::new(bytemuck::Zeroable::zeroed());
    p.usdp_index = SCALE as u64;
    p
}

/// A pool where `usdp` USDPR exists, backed by `usdc`.
fn pool_with(usdp: u64, usdc: u64) -> Box<Ledger> {
    let mut p = empty_pool();
    (p.usdp_shares, p.pool_usdc) = (usdp, usdc);
    p
}

fn worth(p: &Ledger, shares: u64) -> u64 {
    to_value(shares, p.usdp_index).unwrap()
}

/// USDC that left the pool and waits in the books: the buckets a save brings
/// to Solana, and the costs kept on the rollup to buy SOL with.
fn buckets(p: &Ledger) -> u64 {
    p.buckets.iter().sum::<u64>() + p.costs_usdc
}

/// Base world: a config and one custody that deposited `usdc` USDC and `usdp`
/// USDPR shares.
fn base_world(usdc: u64, usdp: u64) -> (Config, Custody) {
    let config = Config {
        custody_usdc: usdc,
        usdp_index: SCALE,
        amm_usd: 1_000 * USD,
        amm_sol: 10 * SOL_LAMPORTS,
        ..Config::default()
    };
    let custody = Custody { owner: owner(7), usdc_deposited: usdc, usdp_deposited: usdp, ..Custody::default() };
    (config, custody)
}

/// What the USDC vault must hold.
fn usdc_vault(c: &Config) -> u64 {
    c.custody_usdc + c.amm_usd + c.pending.iter().sum::<u64>()
}

fn usdp_request(long: bool, margin_usd: u64, leverage: u16) -> OpenRequest {
    OpenRequest { collateral: USDPR, ..usdc_request(long, margin_usd, leverage) }
}

#[test]
fn every_close_pays_usdp_and_the_pool_takes_the_result_in_the_same_step() {
    let (mut t, mut b, mut m, l) = (trader(1_000 * USD, 500 * USD), book(), registry(), limits());
    // 100,500 USDPR exist, covered by 110,500 USDC; 500 of them are this trader's.
    let mut p = pool_with(100_500 * USD, 110_500 * USD);

    // 100 USDC long 10x, +5%.
    let i = open_position(&mut t, &mut m, &l, &usdc_request(true, 100, 10), q(px(100)), &mut p, 10).unwrap();
    assert_eq!((t.usdc_available, p.pool_usdc), (900 * USD, 110_500 * USD), "the USDC margin is the trader's until the close");
    let closed = crate::logic::finalize(&mut t, &mut b, &mut m, i, px(105), REASON_MANUAL, &mut p, 20).unwrap();
    let profit = closed.profit;
    assert_eq!(profit, economics::winning_profit(100 * USD, px(100), px(105), 10, false).unwrap().net);
    assert!(profit > 0);
    assert_eq!((t.usdc_available, t.usdc_swapped), (900 * USD, 100 * USD), "the USDC margin does not come back");
    assert_eq!((closed.shares, t.usdp_available), (100 * USD + profit, 600 * USD + profit), "margin and profit, in USDPR");
    assert_eq!((p.pool_usdc, p.usdp_shares), (110_600 * USD, 100_600 * USD + profit), "the margin joined the pool; the profit is new USDPR");
    assert_eq!((t.usdp_won, t.wins, p.usdp_index), (profit, 1, SCALE as u64));

    // Opened with USDPR: the shares are retired while the position holds their value.
    let (shares, supply) = (t.usdp_available, p.usdp_shares);
    let i = open_position(&mut t, &mut m, &l, &usdp_request(true, 100, 10), q(px(100)), &mut p, 30).unwrap();
    assert_eq!((t.usdp_available, p.usdp_shares, p.usdp_locked), (shares - 100 * USD, supply - 100 * USD, 100 * USD));
    let closed = crate::logic::finalize(&mut t, &mut b, &mut m, i, px(105), REASON_MANUAL, &mut p, 40).unwrap();
    assert_eq!((t.usdp_available, p.usdp_shares, p.usdp_locked), (shares + closed.profit, supply + closed.profit, 0));
    assert_eq!((p.pool_usdc, t.usdc_swapped), (110_600 * USD, 100 * USD), "no USDC moved");

    // A losing close pays what is left, in USDPR, and the pool takes the loss at once.
    let (usdc, shares, index) = (t.usdc_available, t.usdp_available, p.usdp_index);
    let i = open_position(&mut t, &mut m, &l, &usdc_request(true, 100, 10), q(px(100)), &mut p, 50).unwrap();
    let closed = crate::logic::finalize(&mut t, &mut b, &mut m, i, px(98), REASON_MANUAL, &mut p, 60).unwrap();
    assert_eq!((t.usdc_available, t.usdp_lost, t.usdc_swapped), (usdc - 100 * USD, 20 * USD, 200 * USD));
    assert!(p.usdp_index > index, "the dividends of the loss raised the index at once");
    assert_eq!(closed.shares, to_shares(80 * USD, p.usdp_index).unwrap(), "paid at the index after its own loss");
    assert_eq!(t.usdp_available, shares + closed.shares);
    assert_eq!(p.costs_usdc, 20 * USD / 1_000, "a tenth of the 1% owner amount is kept for SOL costs");
    assert!(p.owner_shares > 0, "the rest of it is the owner's, in USDPR");
    assert!(buckets(&p) < 20 * USD && p.total_rewards > 0);

    // A liquidation takes the whole margin, here of a USDPR position.
    let shares = t.usdp_available;
    let i = open_position(&mut t, &mut m, &l, &usdp_request(false, 100, 10), q(px(100)), &mut p, 70).unwrap();
    let taken = shares - t.usdp_available;
    assert_eq!(taken, to_shares_up(100 * USD, p.usdp_index).unwrap());
    let bust = t.slots[i].bust;
    let closed = crate::logic::finalize(&mut t, &mut b, &mut m, i, bust, REASON_LIQUIDATION, &mut p, 80).unwrap();
    assert_eq!((closed.shares, t.usdp_available, t.usdp_lost, p.usdp_locked), (0, shares - taken, 120 * USD, 0));
    // A close at the entry price returns the margin, in USDPR.
    let i = open_position(&mut t, &mut m, &l, &usdc_request(true, 100, 10), q(px(100)), &mut p, 90).unwrap();
    let closed = crate::logic::finalize(&mut t, &mut b, &mut m, i, px(100), REASON_MANUAL, &mut p, 100).unwrap();
    assert_eq!((closed.shares, t.usdc_swapped), (to_shares(100 * USD, p.usdp_index).unwrap(), 300 * USD));

    // Every USDC that entered is the pool's or a bucket's.
    assert_eq!(p.pool_usdc + buckets(&p), 110_500 * USD + t.usdc_swapped);
}

#[test]
fn provide_is_one_to_one_and_redemptions_are_paid_first_in_first_out() {
    let mut p = empty_pool();
    let (mut a, mut b) = (trader(1_000 * USD, 0), Trader { owner: owner(8), ..trader(1_000 * USD, 0) });
    assert_eq!(pool_provide(&mut p, &mut a, 400 * USD).unwrap(), 400 * USD);
    assert_eq!((a.usdc_available, a.usdp_available, p.pool_usdc, p.usdp_shares), (600 * USD, 400 * USD, 400 * USD, 400 * USD));
    assert!(pool_provide(&mut p, &mut a, 0).is_err());
    assert!(pool_provide(&mut p, &mut a, 601 * USD).is_err(), "more USDC than the balance");

    // The pool holds it and nobody is ahead: back in the USDC balance at once.
    assert_eq!(pool_redeem(&mut p, &mut a, 150 * USD).unwrap(), (150 * USD, 150 * USD));
    assert_eq!((a.usdc_available, a.usdp_available), (750 * USD, 250 * USD));
    assert_eq!((p.pool_usdc, p.usdp_shares, p.debt, p.queue_len), (250 * USD, 250 * USD, 0, 0));

    // A short pool: b was paid a profit in new USDPR, which no USDC came in for.
    b.usdp_available = 300 * USD;
    p.usdp_shares += 300 * USD;
    assert_eq!(pool_redeem(&mut p, &mut b, 300 * USD).unwrap(), (300 * USD, 250 * USD), "b takes what the pool has");
    assert_eq!(pool_redeem(&mut p, &mut a, 100 * USD).unwrap(), (100 * USD, 0), "a queues behind b");
    assert_eq!((p.debt, p.queue_len, a.usdc_queued, b.usdc_queued), (150 * USD, 2, 100 * USD, 50 * USD));
    assert_eq!(record_close(&mut a).unwrap_err(), Fault::Balance.into(), "an account in the queue is not closed");

    // USDC that reaches the pool pays the head first, whoever asks.
    p.pool_usdc += 120 * USD;
    assert_eq!(pool_pay_queue(&mut p, &mut a).unwrap(), 0, "a is behind b");
    assert_eq!(pool_pay_queue(&mut p, &mut b).unwrap(), 50 * USD);
    assert_eq!(pool_pay_queue(&mut p, &mut a).unwrap(), 70 * USD);
    assert_eq!((p.debt, p.pool_usdc, p.queue_len, a.usdc_queued, b.usdc_queued), (30 * USD, 0, 1, 30 * USD, 0));
    assert_eq!((a.usdc_available, a.usdc_redeemed), (820 * USD, 220 * USD));
    // Redeeming again while at the tail adds to the same place in the queue.
    assert_eq!(pool_redeem(&mut p, &mut a, 10 * USD).unwrap(), (10 * USD, 0));
    assert_eq!((p.debt, p.queue_len, a.usdp_available), (40 * USD, 1, 140 * USD));
    assert!(pool_redeem(&mut p, &mut a, 0).is_err());
    assert!(pool_redeem(&mut p, &mut a, 141 * USD).is_err(), "more USDPR than the balance");

    // The queue holds QUEUE_LEN owners; the next one is told to wait.
    let mut p = empty_pool();
    for n in 0..=QUEUE_LEN as u8 {
        let mut t = Trader { owner: owner(100 + n), ..trader(0, USD) };
        p.usdp_shares += USD;
        let result = pool_redeem(&mut p, &mut t, USD);
        if (n as usize) < QUEUE_LEN {
            assert_eq!(result.unwrap(), (USD, 0));
        } else {
            assert_eq!(result.unwrap_err(), Fault::Queue.into());
        }
    }
}

/// The owner's rule: a trader holds one balance, USDPR. Deposited USDC is turned
/// into USDPR as soon as the pool is at hand; USDC from a redemption is not.
#[test]
fn deposited_usdc_becomes_usdp_and_redeemed_usdc_is_left_for_the_wallet() {
    let mut p = pool_with(1_000 * USD, 1_500 * USD);
    p.usdp_index = SCALE as u64 * 2;
    let custody = Custody { usdc_deposited: 100 * USD, ..Custody::default() };
    let mut t = trader(0, 0);
    (t.usdc_credited, t.usdc_available) = (0, 0);
    sync_trader(&mut t, &custody);
    assert_eq!((t.usdc_available, t.usdc_credited, t.usdc_flipped), (100 * USD, 100 * USD, 0), "credited as USDC first");
    assert_eq!(pool_flip_deposits(&mut p, &mut t).unwrap(), 100 * USD);
    assert_eq!((t.usdc_available, t.usdp_available, t.usdc_flipped, t.usdc_provided), (0, 50 * USD, 100 * USD, 100 * USD), "100 USDC is 50 shares at index 2");
    assert_eq!((p.pool_usdc, p.usdp_shares), (1_600 * USD, 1_050 * USD));
    assert_eq!(pool_flip_deposits(&mut p, &mut t).unwrap(), 0, "nothing new");

    // Redeemed for the wallet: that USDC is not a deposit and stays USDC.
    let (_, paid) = pool_redeem(&mut p, &mut t, 10 * USD).unwrap();
    assert_eq!((paid, t.usdc_available), (20 * USD, 20 * USD));
    assert_eq!(pool_flip_deposits(&mut p, &mut t).unwrap(), 0);
    assert_eq!(t.usdc_available, 20 * USD);

    // A new deposit while that waits: only the deposit is turned.
    let custody = Custody { usdc_deposited: 130 * USD, ..Custody::default() };
    sync_trader(&mut t, &custody);
    assert_eq!(pool_flip_deposits(&mut p, &mut t).unwrap(), 30 * USD);
    assert_eq!((t.usdc_available, t.usdp_available, t.usdc_flipped), (20 * USD, 55 * USD, 130 * USD));

    // Where the pool is not at hand no deposit is credited at all: USDC waits
    // with the custody instead of becoming a USDC balance, and USDPR waits for
    // the dividend record to be brought up first.
    let custody = Custody { usdc_deposited: 200 * USD, usdp_deposited: 7 * USD, ..Custody::default() };
    let (usdc, usdp, credited) = (t.usdc_available, t.usdp_available, t.usdc_credited);
    t.closing = 1;
    sync_without_deposits(&mut t, &custody);
    assert_eq!((t.usdc_available, t.usdc_credited, t.usdp_available, t.usdp_credited, t.closing), (usdc, credited, usdp, 0, 0));
    // The next instruction that holds the pool credits both, the USDC as USDPR.
    assert_eq!(sync_and_flip(&mut p, &mut t, &custody).unwrap(), 70 * USD);
    assert_eq!((t.usdc_available, t.usdc_credited, t.usdc_flipped, t.usdp_credited), (usdc, 200 * USD, 200 * USD, 7 * USD));
    assert_eq!(t.usdp_available, usdp + 7 * USD + to_shares(70 * USD, p.usdp_index).unwrap());

    // A deposit that already left again (withdrawn as USDC before any flip) turns nothing.
    let mut gone = trader(0, 0);
    (gone.usdc_credited, gone.usdc_available, gone.usdc_flipped) = (40 * USD, 0, 0);
    assert_eq!(pool_flip_deposits(&mut p, &mut gone).unwrap(), 0);
    assert_eq!(gone.usdc_flipped, 40 * USD, "handled all the same");
    // Too little to be a share: left as it is.
    let mut dust = trader(0, 0);
    (dust.usdc_credited, dust.usdc_available, dust.usdc_flipped) = (1, 1, 0);
    assert_eq!(pool_flip_deposits(&mut p, &mut dust).unwrap(), 0);
    assert_eq!((dust.usdc_available, dust.usdp_available), (1, 0));
}

/// The owner's design: before a withdrawal the trader swaps USDC or USDPR for
/// the SOL it costs, so the SOL their account started with is never used up.
#[test]
fn a_fee_swap_buys_the_next_commit_and_always_pays_more_than_it_takes() {
    // SOL at $200: a nearly free commit (20,000 lamports) is worth $0.004, a
    // paid one $0.204. The swap charges a quarter more.
    let price = px(200);
    assert_eq!(FEE_SWAP_PERCENT, 125);
    assert_eq!(fee_swap_price(ACTION_FEE, price).unwrap(), 5_000);
    assert_eq!(fee_swap_price(SETTLE_COST, price).unwrap(), 255_000);
    assert_eq!(fee_swap_price(1, 1).unwrap(), 1, "never nothing");
    assert_eq!(fee_swap_price(ACTION_FEE + 1, px(68)).unwrap(), 1_701, "rounded up");
    for lamports in [1u64, 19_999, ACTION_FEE, SETTLE_COST, 7_777_777] {
        assert!(fee_swap_price(lamports, price).unwrap() > lamports_to_usd(lamports, price).unwrap(), "{lamports}");
    }

    // Paid in USDC: the trader's own USDC goes to the SOL-costs bucket.
    let mut p = pool_with(1_000 * USD, 1_200 * USD);
    let mut t = trader(100 * USD, 50 * USD);
    assert_eq!(pool_fee_swap(&mut p, &mut t, USDC, 5_000).unwrap(), Some(5_000));
    assert_eq!((t.usdc_available, t.usdp_available, p.costs_usdc, p.pool_usdc, p.usdp_shares), (100 * USD - 5_000, 50 * USD, 5_000, 1_200 * USD, 1_000 * USD));

    // Paid in USDPR: shares worth it are burned and their USDC leaves the pool.
    p.usdp_index = SCALE as u64 * 2;
    assert_eq!(pool_fee_swap(&mut p, &mut t, USDPR, 5_000).unwrap(), Some(2_500));
    assert_eq!((t.usdp_available, p.usdp_shares, p.pool_usdc, p.costs_usdc), (50 * USD - 2_500, 1_000 * USD - 2_500, 1_200 * USD - 5_000, 10_000));

    // Nothing changes when the balance, or the pool behind USDPR, does not hold it.
    let (before, pool_before) = (debug(&t), (p.usdp_shares, p.pool_usdc, p.costs_usdc));
    assert_eq!(pool_fee_swap(&mut p, &mut t, USDC, 100 * USD).unwrap(), None);
    assert_eq!(pool_fee_swap(&mut p, &mut t, USDPR, 101 * USD).unwrap(), None);
    let mut short = pool_with(1_000 * USD, 4_999);
    assert_eq!(pool_fee_swap(&mut short, &mut t, USDPR, 5_000).unwrap(), None);
    assert_eq!((debug(&t), (p.usdp_shares, p.pool_usdc, p.costs_usdc), short.costs_usdc), (before, pool_before, 0));
    assert!(pool_fee_swap(&mut p, &mut t, 2, 1).is_err());

    // One swap per commit: the commit spends what the swap bought.
    t.fee_prepaid = ACTION_FEE;
    mark_committed(&mut t, 10);
    assert_eq!((t.fee_prepaid, t.commits), (0, 1));

    // The owner's minimum: a withdrawal takes out at least 1 USDC, or USDPR worth it.
    let index = SCALE as u64;
    let t = trader(100 * USD, 50 * USD);
    assert_eq!(MIN_WITHDRAW_USD, USD);
    assert!(check_min_withdrawal(&t, USDC, USD, index).is_ok());
    assert!(check_min_withdrawal(&t, USDC, USD - 1, index).is_err());
    assert!(check_min_withdrawal(&t, USDPR, USD, index).is_ok());
    assert!(check_min_withdrawal(&t, USDPR, USD - 1, index).is_err());
    assert!(check_min_withdrawal(&t, USDPR, USD / 2, index * 2).is_ok(), "half a share worth 1");
    assert!(check_min_withdrawal(&t, 2, USD, index).is_err());
    // Everything in a currency: at least the minimum too ...
    assert!(check_min_withdrawal(&t, USDC, u64::MAX, index).is_ok());
    let small = trader(USD - 1_700, USD / 4);
    assert!(check_min_withdrawal(&small, USDC, u64::MAX, index).is_err());
    assert!(check_min_withdrawal(&small, USDPR, u64::MAX, index).is_err());
    // ... unless a fee swap was just paid out of it: then what that left may go.
    let swapped = Trader { fee_prepaid: ACTION_FEE, ..small.clone() };
    assert!(check_min_withdrawal(&swapped, USDC, u64::MAX, index).is_ok());
    assert!(check_min_withdrawal(&swapped, USDC, USD - 1_700, index).is_err(), "an amount typed in still needs the minimum");
    // The swap in front of a minimum withdrawal is always affordable: a paid commit costs
    // under 1 USD while SOL is under about 784 USD.
    assert!(fee_swap_price(SETTLE_COST, px(780)).unwrap() < MIN_WITHDRAW_USD);

    // After a swap paid in the withdrawn currency, u64::MAX takes out what is left of it.
    let mut t = trader(100 * USD, 50 * USD);
    pool_fee_swap(&mut pool_with(1_000 * USD, 1_200 * USD), &mut t, USDC, 5_000).unwrap();
    record_withdrawal(&mut t, USDC, u64::MAX).unwrap();
    assert_eq!((t.usdc_available, t.usdc_withdrawn, t.usdp_available), (0, 100 * USD - 5_000, 50 * USD));
    assert!(record_withdrawal(&mut t, USDC, u64::MAX).is_err(), "nothing left");
}

/// The owner's rule (2026-12-04): how a loss is shared depends on how well the
/// pool's USDC covers the USDPR in circulation.
#[test]
fn a_loss_is_shared_by_how_well_the_pool_covers_usdp() {
    // (cover, dividends, SOL) in basis points. The owner's three examples:
    assert_eq!(loss_shares(9_999), (0, 100), "under 100%: 99% grows the pool, 1% SOL");
    assert_eq!(loss_shares(10_300), (300, 100), "103%: 96% pool, 3% dividends, 1% SOL");
    assert_eq!(loss_shares(15_000), (5_000, 500), "150%: 45% pool, 50% dividends, 5% SOL");
    // Dividends are the cover above 100%, point for point. SOL stays 1% up to
    // 110% and rises evenly to 5% at 150%.
    assert_eq!(loss_shares(0), (0, 100));
    assert_eq!(loss_shares(10_000), (0, 100));
    assert_eq!(loss_shares(11_000), (1_000, 100));
    assert_eq!(loss_shares(12_000), (2_000, 200));
    assert_eq!(loss_shares(13_000), (3_000, 300));
    assert_eq!(loss_shares(14_500), (4_500, 450));
    // Both are capped, and the three shares are always the whole loss.
    assert_eq!(loss_shares(30_000), (5_000, 500));
    assert_eq!(loss_shares(u64::MAX), (5_000, 500));
    for cover in (0..=20_000).step_by(7) {
        let (dividends, sol) = loss_shares(cover);
        assert!((100..=500).contains(&sol) && dividends <= 5_000 && dividends + sol <= 5_500, "{cover}");
    }

    // The cover: pool USDC against every USDPR, at its worth, positions opened
    // with USDPR included.
    let mut p = pool_with(900 * USD, 1_030 * USD);
    p.usdp_locked = 100 * USD;
    assert_eq!(pool_cover(&p).unwrap(), 10_300);
    p.usdp_index = SCALE as u64 * 2;
    assert_eq!(pool_cover(&p).unwrap(), 5_421, "1,030 against 1,800 + 100");
    p.usdp_index = SCALE as u64;
    p.debt = 1;
    assert_eq!(pool_cover(&p).unwrap(), 0, "redemptions are queued: the pool is short");
    assert_eq!(pool_cover(&empty_pool()).unwrap(), 0);
    assert_eq!(pool_cover(&pool_with(0, 5)).unwrap(), u64::MAX, "no USDPR to cover");

    // A liquidated 100 USDC position against 1,000 USDPR at each cover. Only
    // the costs part (a tenth of the owner amount) leaves the pool, as USDC
    // for SOL; the dividends and the owner's part stay in it as USDPR's worth.
    for (usdc, dividends, fee) in [(990, 0, 1), (1_000, 0, 1), (1_030, 3, 1), (1_500, 50, 5), (9_000, 50, 5)] {
        let (mut b, mut m, l) = (book(), registry(), limits());
        let mut p = pool_with(1_000 * USD, usdc * USD);
        let mut loser = Trader { owner: owner(9), ..trader(500 * USD, 0) };
        let i = open_position(&mut loser, &mut m, &l, &usdc_request(true, 100, 10), q(px(100)), &mut p, 10).unwrap();
        let bust = loser.slots[i].bust;
        crate::logic::finalize(&mut loser, &mut b, &mut m, i, bust, REASON_LIQUIDATION, &mut p, 20).unwrap();
        let costs = fee * USD / 10;
        assert_eq!((p.pool_usdc, p.total_rewards, p.costs_usdc), ((usdc + 100) * USD - costs, dividends * USD, costs), "cover {usdc}");
        assert_eq!(worth(&p, 1_000 * USD), (1_000 + dividends) * USD, "cover {usdc}");
        assert_eq!(buckets(&p), costs, "nothing goes to any other bucket");
        // The owner's nine tenths, in USDPR, priced after the dividends.
        let owner = to_shares(fee * USD - costs, p.usdp_index).unwrap();
        assert_eq!((p.owner_shares, p.usdp_shares), (owner, 1_000 * USD + owner), "cover {usdc}");
        assert!(worth(&p, owner) <= fee * USD - costs && worth(&p, owner) + 2 > fee * USD - costs);

        // The admin moves it to a trading account, where it is USDPR like any other.
        let mut account = trader(0, 0);
        assert!(pool_claim_owner(&mut p, &mut account, owner + 1).is_err());
        assert!(pool_claim_owner(&mut p, &mut account, 0).is_err());
        pool_claim_owner(&mut p, &mut account, owner).unwrap();
        assert_eq!((p.owner_shares, account.usdp_available, p.usdp_shares), (0, owner, 1_000 * USD + owner));
    }
}

/// Results are visible on the rollup the instant they happen, and so is what
/// they do to the pool: there is nothing to get in front of.
#[test]
fn a_loss_raises_every_usdp_at_once_and_a_late_provider_gains_nothing_from_it() {
    let (mut b, mut m, l) = (book(), registry(), limits());
    let mut p = pool_with(100_000 * USD, 120_000 * USD);
    // A holder with 1,000 of the 100,000 USDPR, and a trader who is liquidated.
    let holder = trader(0, 1_000 * USD);
    let mut loser = Trader { owner: owner(9), ..trader(500 * USD, 0) };
    let i = open_position(&mut loser, &mut m, &l, &usdc_request(true, 100, 10), q(px(100)), &mut p, 10).unwrap();
    let bust = loser.slots[i].bust;
    crate::logic::finalize(&mut loser, &mut b, &mut m, i, bust, REASON_LIQUIDATION, &mut p, 20).unwrap();
    let grown = worth(&p, holder.usdp_available);
    assert!(grown > 1_000 * USD && p.total_rewards > 0, "{grown}");
    assert_eq!((loser.usdp_available, loser.usdp_lost, p.pool_usdc + buckets(&p)), (0, 100 * USD, 120_100 * USD));

    // Someone who provides right after buys in at the new value: in and out
    // returns what was put in, to within rounding, never more.
    let mut late = Trader { owner: owner(10), ..trader(10_000_000 * USD, 0) };
    let shares = pool_provide(&mut p, &mut late, 10_000_000 * USD).unwrap();
    pool_redeem(&mut p, &mut late, shares).unwrap();
    assert!(late.usdc_available <= 10_000_000 * USD && late.usdc_available + 2 > 10_000_000 * USD, "{}", late.usdc_available);
    assert!(worth(&p, holder.usdp_available) >= grown, "the holder kept all of it");
}

#[test]
fn base_only_sends_what_left_for_the_wallet() {
    let (mut config, mut custody) = base_world(300 * USD, 200 * USD);
    let mut t = trader(300 * USD, 200 * USD);
    record_withdrawal(&mut t, USDC, 100 * USD).unwrap();
    record_withdrawal(&mut t, USDPR, 50 * USD).unwrap();
    assert!(record_withdrawal(&mut t, 2, 1).is_err());
    assert!(unsettled(&t));

    // Token accounts that cannot be paid: recorded, and waiting.
    let out = apply_snapshot_with(&mut config, &mut custody, &snapshot(&t), false, false).unwrap();
    assert_eq!(out, ApplyOutcome { usdc_withdrawn: 100 * USD, usdc_paid: 0, usdp_withdrawn: 50 * USD, usdp_minted: 0 });
    assert_eq!((custody.withdraw_due, custody.usdp_due, config.custody_usdc), (100 * USD, 50 * USD, 300 * USD));
    // A later apply with accounts that can be paid sends both.
    let out = apply_snapshot(&mut config, &mut custody, &snapshot(&t)).unwrap();
    assert_eq!(out, ApplyOutcome { usdc_withdrawn: 0, usdc_paid: 100 * USD, usdp_withdrawn: 0, usdp_minted: 50 * USD });
    assert_eq!((custody.withdraw_due, custody.usdp_due, config.custody_usdc), (0, 0, 200 * USD));
    // Replays settle nothing.
    assert_eq!(apply_snapshot(&mut config, &mut custody, &snapshot(&t)).unwrap(), ApplyOutcome::default());

    // Results are final on the rollup: they are nothing base has to hear about.
    let digest = fingerprint(&t);
    (t.usdp_lost, t.usdp_won, t.usdc_swapped, t.usdc_provided, t.usdc_redeemed) = (5, 7, 9, 11, 13);
    assert_eq!(fingerprint(&t), digest);
    assert_eq!(apply_snapshot(&mut config, &mut custody, &snapshot(&t)).unwrap(), ApplyOutcome::default());

    // A snapshot credited with more than was deposited is refused, and so is
    // a withdrawal the books' USDC cannot cover.
    for over in [Trader { usdc_credited: 301 * USD, ..t.clone() }, Trader { usdp_credited: 201 * USD, ..t.clone() }] {
        assert_eq!(apply_snapshot(&mut config, &mut custody, &snapshot(&over)).unwrap_err(), Fault::Snapshot.into());
    }
    let greedy = Trader { usdc_withdrawn: 1_000 * USD, ..t.clone() };
    assert_eq!(apply_snapshot(&mut config, &mut custody, &snapshot(&greedy)).unwrap_err(), Fault::Funds.into());
}

// =====================================================================
// couriers: the second road to Solana
// =====================================================================

/// A courier loaded on the rollup with `t`'s counters at `now`, as base sees
/// it once that commit has landed.
fn loaded(t: &Trader, custody: &Custody, now: i64) -> Courier {
    let mut c = Courier { index: 3, bump: 250, ..Courier::default() };
    courier_load(&mut c, t, custody, now, 0);
    c
}

#[test]
fn a_courier_carries_what_the_trader_commit_would_and_base_pays_once() {
    let (mut config, mut custody) = base_world(300 * USD, 200 * USD);
    custody.legacy_last_claim_id = 1_700_000_000;
    let mint = owner(4);
    let mut t = Trader { usdc_mint: mint, ..trader(300 * USD, 200 * USD) };
    record_withdrawal(&mut t, USDC, 100 * USD).unwrap();
    record_withdrawal(&mut t, USDPR, 50 * USD).unwrap();

    // The courier's message is the trader's counters, nothing else.
    let courier = loaded(&t, &custody, 500);
    assert_eq!((courier.owner, courier.generation, courier.sent_at, courier.sends), (t.owner, 1_700_000_000, 500, 1));
    let by_courier = courier_snapshot(&courier, &custody, mint).unwrap();
    let by_trader = snapshot(&t);
    assert_eq!(
        (by_courier.owner, by_courier.usdc_mint, by_courier.usdc_credited, by_courier.usdp_credited),
        (by_trader.owner, by_trader.usdc_mint, by_trader.usdc_credited, by_trader.usdp_credited)
    );
    assert_eq!(
        (by_courier.usdc_withdrawn, by_courier.usdp_withdrawn),
        (by_trader.usdc_withdrawn, by_trader.usdp_withdrawn)
    );

    // Either road pays exactly what the other would, and the second one nothing.
    let paid = ApplyOutcome { usdc_withdrawn: 100 * USD, usdc_paid: 100 * USD, usdp_withdrawn: 50 * USD, usdp_minted: 50 * USD };
    let (mut config_b, mut custody_b) = (config.clone(), custody.clone());
    assert_eq!(apply_snapshot(&mut config, &mut custody, &by_courier).unwrap(), paid);
    assert_eq!(apply_snapshot(&mut config, &mut custody, &by_trader).unwrap(), ApplyOutcome::default());
    assert_eq!(apply_snapshot(&mut config_b, &mut custody_b, &by_trader).unwrap(), paid);
    assert_eq!(apply_snapshot(&mut config_b, &mut custody_b, &by_courier).unwrap(), ApplyOutcome::default());
    assert_eq!((debug(&config), debug(&custody)), (debug(&config_b), debug(&custody_b)), "same books by either road");
    assert_eq!(config.custody_usdc, 200 * USD);

    // A later withdrawal by the other road, then the old courier again: nothing.
    record_withdrawal(&mut t, USDC, 20 * USD).unwrap();
    let out = apply_snapshot(&mut config, &mut custody, &snapshot(&t)).unwrap();
    assert_eq!((out.usdc_paid, out.usdp_minted), (20 * USD, 0));
    assert_eq!(apply_snapshot(&mut config, &mut custody, &by_courier).unwrap(), ApplyOutcome::default());
    assert_eq!((custody.applied_usdc_withdrawn, custody.applied_usdp_withdrawn), (120 * USD, 50 * USD));

    // A courier, like a commit, waits for a token account that can be paid.
    record_withdrawal(&mut t, USDPR, 10 * USD).unwrap();
    let again = courier_snapshot(&loaded(&t, &custody, 600), &custody, mint).unwrap();
    let out = apply_snapshot_with(&mut config, &mut custody, &again, true, false).unwrap();
    assert_eq!((out.usdp_withdrawn, out.usdp_minted, custody.usdp_due), (10 * USD, 0, 10 * USD));
    let out = apply_snapshot(&mut config, &mut custody, &again).unwrap();
    assert_eq!((out.usdp_minted, custody.usdp_due), (10 * USD, 0));
}

#[test]
fn a_courier_message_reaches_only_its_owner_and_custody() {
    let (_, mut custody) = base_world(300 * USD, 0);
    custody.legacy_last_claim_id = 77;
    let mut t = trader(300 * USD, 0);
    record_withdrawal(&mut t, USDC, 100 * USD).unwrap();
    let courier = loaded(&t, &custody, 500);
    assert!(courier_snapshot(&courier, &custody, owner(4)).is_some());

    // A courier that was never sent carries nothing, whoever asks.
    let empty = Courier { index: 3, bump: 250, ..Courier::default() };
    assert!(courier_snapshot(&empty, &custody, owner(4)).is_none());
    assert!(courier_snapshot(&empty, &Custody::default(), owner(4)).is_none(), "not even for an all-zero custody");

    // Someone else's custody.
    let other = Custody { owner: owner(8), ..custody.clone() };
    assert!(courier_snapshot(&courier, &other, owner(4)).is_none());

    // The same owner's custody, closed and created again: its counters start
    // at zero, so the old message would pay the old withdrawals a second time.
    let recreated = Custody { owner: owner(7), usdc_deposited: 500 * USD, legacy_last_claim_id: 78, ..Custody::default() };
    assert!(courier_snapshot(&courier, &recreated, owner(4)).is_none());

    // The courier moves on to another owner: the first one's custody no longer matches.
    let mut courier = courier;
    let mut second = Trader { owner: owner(8), ..trader(50 * USD, 0) };
    record_withdrawal(&mut second, USDC, 5 * USD).unwrap();
    courier_load(&mut courier, &second, &other, 600, 0);
    assert!(courier_snapshot(&courier, &custody, owner(4)).is_none());
    assert_eq!(courier_snapshot(&courier, &other, owner(4)).unwrap().usdc_withdrawn, 5 * USD);
    assert_eq!(courier.sends, 2);
}

#[test]
fn a_courier_goes_only_when_solana_is_behind_and_the_withdrawal_is_late() {
    let (mut config, mut custody) = base_world(300 * USD, 0);
    let mut t = trader(300 * USD, 0);
    assert_eq!(check_relay(&t, &custody, 1_000).unwrap_err(), Fault::NothingToRelay.into());

    // A withdrawal sent by the trader's own commit a moment ago.
    record_withdrawal(&mut t, USDC, 100 * USD).unwrap();
    mark_committed(&mut t, 1_000);
    assert!(behind(&t, &custody));
    assert_eq!(check_relay(&t, &custody, 1_000).unwrap_err(), Fault::RelayEarly.into());
    assert_eq!(check_relay(&t, &custody, 1_000 + RELAY_WAIT_SECONDS - 1).unwrap_err(), Fault::RelayEarly.into());
    check_relay(&t, &custody, 1_000 + RELAY_WAIT_SECONDS).unwrap();

    // A courier already went: the next one waits as long again.
    let mut relayed = t.clone();
    relayed.relayed_at = 1_100;
    assert_eq!(check_relay(&relayed, &custody, 1_100 + RELAY_WAIT_SECONDS - 1).unwrap_err(), Fault::RelayEarly.into());
    check_relay(&relayed, &custody, 1_100 + RELAY_WAIT_SECONDS).unwrap();

    // A withdrawal no road has taken yet goes at once.
    let mut unsent = t.clone();
    record_withdrawal(&mut unsent, USDC, 1 * USD).unwrap();
    assert!(unsettled(&unsent));
    check_relay(&unsent, &custody, 1_000).unwrap();

    // Once Solana has it there is nothing to carry, however long ago it was sent.
    apply_snapshot(&mut config, &mut custody, &snapshot(&t)).unwrap();
    assert!(!behind(&t, &custody));
    assert_eq!(check_relay(&t, &custody, 9_999_999).unwrap_err(), Fault::NothingToRelay.into());
}

#[test]
fn a_withdrawal_by_courier_leaves_the_traders_own_commit_alone() {
    let mut t = trader(300 * USD, 0);
    (t.commits, t.last_commit_ts, t.fee_prepaid) = (7, 900, 20_000);
    record_withdrawal(&mut t, USDC, 100 * USD).unwrap();
    assert!(unsettled(&t));
    mark_relayed(&mut t, 1_000);
    assert!(!unsettled(&t), "sent: nothing waits on the rollup");
    assert_eq!((t.commits, t.last_commit_ts), (7, 900), "the trader's commit was not used");
    assert_eq!((t.relayed_at, t.fee_prepaid, t.dirty_since), (1_000, 0, 0));
    assert_er_invariant(&t);
}

#[test]
fn a_courier_costs_what_a_commit_costs() {
    assert_eq!(courier_cost(0), ACTION_FEE);
    assert_eq!(courier_cost(FREE_COMMITS - 1), ACTION_FEE);
    assert_eq!(courier_cost(FREE_COMMITS), SETTLE_COST);
    assert_eq!(MIN_COURIER_CREDIT, FREE_COMMITS * ACTION_FEE);
    assert_eq!(8 + Courier::INIT_SPACE, 133);
}

/// A courier sent with a withdrawal carries what a USDPR share was worth
/// then, in the first of the words its account always had to spare: the
/// couriers that exist need no change.
#[test]
fn a_courier_carries_the_index_in_the_room_it_always_had() {
    use anchor_lang::{AccountDeserialize, AccountSerialize};
    let (_, custody) = base_world(300 * USD, 0);
    let t = trader(300 * USD, 0);
    let index = (SCALE + SCALE / 40) as u64;
    let mut courier = Courier { index: 3, bump: 250, ..Courier::default() };
    courier_load(&mut courier, &t, &custody, 500, index);
    assert_eq!(courier.usdp_index, index);

    // On the account it follows the withdrawal totals, where the spare words began.
    let mut data = Vec::new();
    courier.try_serialize(&mut data).unwrap();
    assert_eq!(data.len(), 8 + Courier::INIT_SPACE);
    assert_eq!(data[93..101], t.usdp_withdrawn.to_le_bytes());
    assert_eq!(data[101..109], index.to_le_bytes());
    assert_eq!(data[109..133], [0u8; 24]);

    // A message written before the field has zeros there: it carries none.
    let mut old = data.clone();
    old[101..109].fill(0);
    let read = Courier::try_deserialize(&mut &old[..]).unwrap();
    assert_eq!((read.usdp_index, read.sends, read.owner), (0, 1, t.owner));

    // A sending that reads no ledger (a relay) carries none either: an index
    // from an earlier withdrawal is not sent a second time as if it were new.
    courier_load(&mut courier, &t, &custody, 600, 0);
    assert_eq!((courier.usdp_index, courier.sends), (0, 2));
}

#[test]
fn the_mint_is_only_ever_shown_a_higher_index() {
    let at = |thousandths: u128| SCALE + SCALE * thousandths / 1_000;
    // Nothing carried, or not an index (it starts at SCALE and only rises).
    assert_eq!(raised_multiplier(0, 1.0), None);
    assert_eq!(raised_multiplier(SCALE - 1, 0.5), None);
    assert_eq!(raised_multiplier(SCALE, 1.0), None, "a new mint already shows the index it starts at");
    // The first rise, and a later one.
    assert_eq!(raised_multiplier(at(25), 1.0), Some(1.025));
    assert_eq!(raised_multiplier(at(50), 1.025), Some(1.05));
    // The same index again, and an older one arriving late (a courier
    // overtaken by another, a save from before the last withdrawal): nothing.
    assert_eq!(raised_multiplier(at(50), 1.05), None);
    assert_eq!(raised_multiplier(at(25), 1.05), None);
    // A mint whose multiplier is not a number is left alone.
    assert_eq!(raised_multiplier(at(50), f64::NAN), None);
    // The largest index there can be is still a multiplier the token program takes.
    let most = raised_multiplier(u64::MAX as u128, 1.0).unwrap();
    assert!(most.is_normal() && most.is_sign_positive() && most > 1.0);
}

/// Random sessions of two traders withdrawing, with every commit and courier
/// delivered late, twice, out of order or never: base never pays a cent more
/// than was withdrawn, and has paid all of it once the newest state has
/// arrived by any road.
#[test]
fn both_roads_in_any_order_pay_every_withdrawal_exactly_once() {
    let mut seed = 0x5eed_c0de_u64;
    let mut next = |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    for _ in 0..300 {
        let deposit = 1_000 * USD;
        let mut config = Config { custody_usdc: 2 * deposit, usdp_index: SCALE, ..Config::default() };
        let mut custodies = [
            Custody { owner: owner(7), usdc_deposited: deposit, usdp_deposited: deposit, legacy_last_claim_id: 11, ..Custody::default() },
            Custody { owner: owner(8), usdc_deposited: deposit, usdp_deposited: deposit, legacy_last_claim_id: 12, ..Custody::default() },
        ];
        let mut traders = [trader(deposit, deposit), Trader { owner: owner(8), ..trader(deposit, deposit) }];
        // Everything ever sent, by either road, still in flight (or lost).
        let mut flying: Vec<(usize, TraderSnapshot)> = Vec::new();
        let mut couriers = [Courier::default(), Courier { index: 1, ..Courier::default() }];
        let mut paid = [(0u64, 0u64); 2];

        for step in 0..60 {
            let who = next(2) as usize;
            match next(5) {
                // Withdraw and send by the trader's own commit, by courier, or (legacy) not at all.
                0 | 1 => {
                    let collateral = next(2) as u8;
                    let amount = 1 + next(40 * USD);
                    if record_withdrawal(&mut traders[who], collateral, amount).is_ok() {
                        match next(3) {
                            0 => {
                                mark_committed(&mut traders[who], step);
                                flying.push((who, snapshot(&traders[who])));
                            }
                            1 => {
                                mark_relayed(&mut traders[who], step);
                                let via = next(2) as usize;
                                courier_load(&mut couriers[via], &traders[who], &custodies[who], step, 0);
                                flying.push((who, courier_snapshot(&couriers[via], &custodies[who], Pubkey::default()).unwrap()));
                            }
                            _ => {}
                        }
                    }
                }
                // A late withdrawal goes again by courier.
                2 => {
                    if check_relay(&traders[who], &custodies[who], step + RELAY_WAIT_SECONDS).is_ok() {
                        let via = next(2) as usize;
                        courier_load(&mut couriers[via], &traders[who], &custodies[who], step, 0);
                        flying.push((who, courier_snapshot(&couriers[via], &custodies[who], Pubkey::default()).unwrap()));
                    }
                }
                // Something in flight lands (and may land again later), or is lost.
                _ => {
                    if !flying.is_empty() {
                        let i = next(flying.len() as u64) as usize;
                        let (to, snap) = flying[i];
                        let out = apply_snapshot(&mut config, &mut custodies[to], &snap).unwrap();
                        paid[to] = (paid[to].0 + out.usdc_paid, paid[to].1 + out.usdp_minted);
                        if next(3) == 0 {
                            flying.remove(i);
                        }
                    }
                }
            }
            for i in 0..2 {
                assert!(paid[i].0 <= traders[i].usdc_withdrawn && paid[i].1 <= traders[i].usdp_withdrawn, "never more than withdrawn");
                assert_eq!(paid[i], (custodies[i].applied_usdc_withdrawn, custodies[i].applied_usdp_withdrawn));
                // A message is valid only for its own custody.
                for c in &couriers {
                    if let Some(s) = courier_snapshot(c, &custodies[i], Pubkey::default()) {
                        assert_eq!(s.owner, traders[i].owner);
                    }
                }
            }
            assert_eq!(config.custody_usdc, 2 * deposit - paid[0].0 - paid[1].0, "the vault's books");
        }

        // The newest state of each trader arrives by one road, chosen at random.
        for i in 0..2 {
            let snap = if next(2) == 0 {
                snapshot(&traders[i])
            } else {
                courier_load(&mut couriers[0], &traders[i], &custodies[i], 99, 0);
                courier_snapshot(&couriers[0], &custodies[i], Pubkey::default()).unwrap()
            };
            let out = apply_snapshot(&mut config, &mut custodies[i], &snap).unwrap();
            paid[i] = (paid[i].0 + out.usdc_paid, paid[i].1 + out.usdp_minted);
            assert_eq!(paid[i], (traders[i].usdc_withdrawn, traders[i].usdp_withdrawn), "all of it, once");
            assert!(!behind(&traders[i], &custodies[i]));
        }
        // And whatever is still in flight changes nothing when it lands afterwards.
        for (to, snap) in flying {
            assert_eq!(apply_snapshot(&mut config, &mut custodies[to], &snap).unwrap(), ApplyOutcome::default());
        }
    }
}

#[test]
fn courier_metas_match_apply_courier_account_order() {
    let (courier, owner_key, owner_usdc, custody) =
        (Pubkey::new_unique(), Pubkey::new_unique(), Pubkey::new_unique(), Pubkey::new_unique());
    let action = er::courier_metas(&courier, &owner_key, &owner_usdc, &custody);
    let owner_usdp = Pubkey::find_program_address(
        &[owner_key.as_ref(), TOKEN_2022.as_ref(), USDPR_MINT.as_ref()],
        &anchor_spl::associated_token::ID,
    )
    .0;
    let metas = crate::accounts::ApplyCourier {
        config: CONFIG_ADDRESS,
        custody,
        courier,
        usdc_vault: USDC_VAULT_ADDRESS,
        owner_usdc,
        usdp_mint: USDPR_MINT,
        owner_usdp,
        token_program: anchor_spl::token::ID,
        token_2022: TOKEN_2022,
    }
    .to_account_metas(None);
    assert_eq!(metas.len(), action.len());
    for (meta, short) in metas.iter().zip(action.iter()) {
        assert_eq!((meta.pubkey, meta.is_writable), (short.pubkey, short.is_writable));
        assert!(!meta.is_signer, "apply_courier is permissionless");
    }
    assert!(!action[2].is_writable, "the courier is only read on Solana");

    // `courier_withdraw` takes the accounts of `withdraw`, then the courier.
    let (owner, trader) = (Pubkey::new_unique(), Pubkey::new_unique());
    let flags = |metas: Vec<anchor_lang::prelude::AccountMeta>| -> Vec<(Pubkey, bool, bool)> {
        metas.into_iter().map(|m| (m.pubkey, m.is_writable, m.is_signer)).collect()
    };
    let withdraw = flags(
        crate::accounts::Withdraw {
            owner,
            trader,
            custody,
            magic_context: MAGIC_CONTEXT,
            magic_program: MAGIC_PROGRAM,
            magic_fee_vault: MAGIC_FEE_VAULT,
            ledger: LEDGER_ADDRESS,
        }
        .to_account_metas(None),
    );
    let by_courier = flags(
        crate::accounts::CourierWithdraw {
            owner,
            trader,
            custody,
            magic_context: MAGIC_CONTEXT,
            magic_program: MAGIC_PROGRAM,
            magic_fee_vault: MAGIC_FEE_VAULT,
            ledger: LEDGER_ADDRESS,
            courier,
        }
        .to_account_metas(None),
    );
    assert_eq!(by_courier[..7], withdraw[..]);
    assert_eq!(by_courier[7..], [(courier, true, false)]);
    // `relay` only reads the trader: it also carries one that is closing.
    let relay = flags(
        crate::accounts::Relay {
            owner,
            trader,
            custody,
            courier,
            magic_context: MAGIC_CONTEXT,
            magic_program: MAGIC_PROGRAM,
            magic_fee_vault: MAGIC_FEE_VAULT,
        }
        .to_account_metas(None),
    );
    assert_eq!(relay[..4], [(owner, false, true), (trader, false, false), (custody, false, false), (courier, true, false)]);
}

#[test]
fn a_save_brings_the_new_bucket_amounts_and_the_index_over() {
    let (mut config, _) = base_world(1_000 * USD, 0);
    let vault = usdc_vault(&config);
    let mut p = empty_pool();
    p.buckets = [0, 10, 20, 30, 40, 50];
    (p.pool_usdc, p.usdp_shares, p.usdp_index, p.total_rewards) = (777, 5, SCALE as u64 + 3, 9);
    assert_eq!(sync_pool(&mut config, &p).unwrap(), 150);
    assert_eq!((config.pending, config.custody_usdc), ([0, 10, 20, 30, 40, 50], 1_000 * USD - 150));
    assert_eq!((config.treasury, config.usdp_shares, config.usdp_index, config.total_rewards), (777, 5, SCALE + 3, 9));
    assert_eq!(usdc_vault(&config), vault, "the USDC only changed hands inside the vault");
    // The same save again brings nothing; a later one only what is new.
    assert_eq!(sync_pool(&mut config, &p).unwrap(), 0);
    p.buckets[5] += 7;
    assert_eq!(sync_pool(&mut config, &p).unwrap(), 7);
    assert_eq!((config.pending[5], usdc_vault(&config)), (57, vault));
    // More than the books hold is refused.
    p.buckets[1] += 2_000 * USD;
    assert_eq!(sync_pool(&mut config, &p).unwrap_err(), Fault::Funds.into());
}

/// Deterministic pseudo-random numbers for the session test (xorshift64*).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// Uniform in `0..n` (`n > 0`).
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// Random sessions of three traders against one pool: opens in USDC and USDPR,
/// closes (wins, losses, liquidations), provides, redemptions, queue payouts,
/// deposits and withdrawals of both currencies in any order. After every step
/// every USDC is a trader's, the pool's or a bucket's, every USDPR share is in
/// a trading account or a wallet, the queue owes exactly what the traders are
/// owed, the index has not fallen, and every account's dividend record is what
/// its USDPR was paid, counted here rise by rise.
#[test]
fn random_sessions_conserve_every_usdc_and_every_share() {
    let (mut queued, mut liquidated, mut grew, mut redeemed, mut paid) = (0, 0, 0, 0, 0);
    // Dividends counted over all sessions, and how many accounts ended a session with a record of some.
    let (mut dividends, mut earners) = (0u64, 0);
    // Sales of SOL to the Reserve that went through.
    let mut sold = 0;
    // Sized to the pool, positions rarely leave it short: enough sessions that the queue is paid often.
    for seed in 1..=400u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let mut p = empty_pool();
        let (mut b, mut m, l) = (book(), registry(), limits());
        let mut traders: Vec<Trader> =
            (0..3u8).map(|n| Trader { owner: owner(20 + n), ..trader((1 + rng.below(500)) * USD, 0) }).collect();
        let mut deposited: u64 = traders.iter().map(|t| t.usdc_credited).sum();
        // USDC that left for the wallets, and each wallet's USDPR shares.
        let (mut withdrawn, mut wallet) = (0u64, [0u64; 3]);
        let (mut now, mut index) = (1_000i64, p.usdp_index);
        // The records start with the session; `counted` is each trader's dividends added up at every rise.
        traders.iter_mut().for_each(|t| settle_dividends(t, index));
        let (mut counted, mut rises) = ([0u64; 3], 0u64);

        for _ in 0..120 {
            now += 1 + rng.below(30) as i64;
            let who = rng.below(3) as usize;
            let before: Vec<u64> = traders.iter().map(|t| t.usdp_available).collect();
            {
                let t = &mut traders[who];
                let action = rng.below(12);
                // A withdrawal or a deposit reaches a trader through `sync_and_flip`,
                // which brings the record up; the rest hold the pool and do it themselves.
                if action >= 10 {
                    settle_dividends(t, p.usdp_index);
                }
                match action {
                    // Open with a random share of either balance.
                    0..=3 => {
                        let collateral = rng.below(2) as u8;
                        let have = if collateral == USDPR { worth(&p, t.usdp_available) } else { t.usdc_available };
                        let leverage = 1 + rng.below(100) as u16;
                        // The pool allows ten times its USDC as the leveraged total of a position.
                        let cap = have.min(position_cap(&p) / leverage as u64);
                        if cap >= l.min_entry_usd {
                            let req = OpenRequest {
                                margin: l.min_entry_usd + rng.below(cap - l.min_entry_usd + 1),
                                collateral,
                                long: rng.below(2) == 0,
                                leverage,
                                ..usdc_request(true, 0, 1)
                            };
                            // A full book, a coarse price or a share short by rounding refuses; fine.
                            let _ = open_position(t, &mut m, &l, &req, q(px(100)), &mut p, now);
                        }
                    }
                    // Close a random open slot somewhere within +-3% of entry.
                    4..=6 => {
                        let open: Vec<usize> = (0..MAX_SLOTS).filter(|i| t.slots[*i].state == SLOT_OPEN).collect();
                        if !open.is_empty() {
                            let i = open[rng.below(open.len() as u64) as usize];
                            let slot = t.slots[i];
                            let price = px(97) + rng.below(px(6));
                            let reason = if math::crossed(price, slot.bust, slot.long) { REASON_LIQUIDATION } else { REASON_MANUAL };
                            liquidated += usize::from(reason == REASON_LIQUIDATION);
                            crate::logic::finalize(t, &mut b, &mut m, i, price, reason, &mut p, now)
                                .unwrap_or_else(|e| panic!("seed {seed}: close failed: {e:?}"));
                        }
                    }
                    7 => {
                        if t.usdc_available > 0 {
                            let amount = 1 + rng.below(t.usdc_available);
                            if to_shares(amount, p.usdp_index).unwrap() > 0 {
                                pool_provide(&mut p, t, amount).unwrap();
                            }
                        }
                    }
                    8 => {
                        if t.usdp_available > 0 {
                            // Often everything at once: positions are sized to the pool, so it only
                            // runs short (and the queue forms) when winners take all they hold.
                            let shares = if rng.below(3) == 0 { t.usdp_available } else { 1 + rng.below(t.usdp_available) };
                            if worth(&p, shares) > 0 {
                                // A full queue tells the trader to wait.
                                redeemed += usize::from(pool_redeem(&mut p, t, shares).is_ok());
                            }
                        }
                    }
                    9 => {
                        paid += usize::from(pool_pay_queue(&mut p, t).unwrap() > 0);
                        // And the Reserve buys SOL with the costs it has set aside, when it has any.
                        let (offered, spare, price) = (1_000_000 + rng.below(SOL_LAMPORTS), rng.below(SOL_TARGET_LAMPORTS), px(20) + rng.below(px(300)));
                        sold += usize::from(pool_buy_sol(&mut p, t, offered, spare, price).is_ok());
                    }
                    // Take part of either balance out to the wallet.
                    10 => {
                        if rng.below(2) == 0 && t.usdc_available > 0 {
                            let amount = 1 + rng.below(t.usdc_available);
                            record_withdrawal(t, USDC, amount).unwrap();
                            withdrawn += amount;
                        } else if t.usdp_available > 0 {
                            let shares = 1 + rng.below(t.usdp_available);
                            record_withdrawal(t, USDPR, shares).unwrap();
                            wallet[who] += shares;
                        }
                    }
                    // A deposit from the wallet: USDC, or USDPR shares.
                    _ => {
                        if rng.below(2) == 0 || wallet[who] == 0 {
                            let amount = (1 + rng.below(50)) * USD;
                            t.usdc_credited += amount;
                            t.usdc_available += amount;
                            deposited += amount;
                        } else {
                            let shares = 1 + rng.below(wallet[who]);
                            wallet[who] -= shares;
                            t.usdp_credited += shares;
                            t.usdp_available += shares;
                        }
                    }
                }
            }
            let held: u64 = traders.iter().map(|t| t.usdc_available + margins_in_use(t, USDC)).sum();
            assert_eq!(
                deposited - withdrawn,
                held + p.pool_usdc + buckets(&p),
                "seed {seed}: every USDC is a trader's, the pool's or a bucket's"
            );
            let shares: u64 = traders.iter().map(|t| t.usdp_available).sum::<u64>() + wallet.iter().sum::<u64>() + p.owner_shares;
            assert_eq!(p.usdp_shares, shares, "seed {seed}: every share is in a trading account, a wallet, or the owner's");
            assert_eq!(p.usdp_locked, traders.iter().map(|t| margins_in_use(t, USDPR)).sum::<u64>(), "seed {seed}");
            let (queue, owed): (u64, u64) =
                (p.queue.iter().map(|r| r.amount).sum(), traders.iter().map(|t| t.usdc_queued).sum());
            assert_eq!((queue, owed), (p.debt, p.debt), "seed {seed}: the queue owes what the traders are owed");
            assert!(p.usdp_index >= index, "seed {seed}: the index fell");
            if p.usdp_index > index {
                rises += 1;
                (0..3).for_each(|i| counted[i] += dividend(before[i], index, p.usdp_index));
            }
            for (i, t) in traders.iter().enumerate() {
                // The record, with what any reader adds for the time since it was brought up.
                let recorded = t.dividends + dividend(t.usdp_available, t.dividend_index, p.usdp_index);
                // It rounds down once per stretch instead of once per rise: never under, and under one atom per rise over.
                assert!(counted[i] <= recorded && recorded <= counted[i] + rises, "seed {seed}: trader {i} recorded {recorded}, counted {}", counted[i]);
            }
            let recorded: u64 = traders.iter().map(|t| t.dividends + dividend(t.usdp_available, t.dividend_index, p.usdp_index)).sum();
            assert!(recorded <= p.total_rewards, "seed {seed}: more recorded than the pool paid");
            grew += usize::from(p.usdp_index > index);
            queued += usize::from(p.debt > 0);
            index = p.usdp_index;
        }
        dividends += counted.iter().sum::<u64>();
        earners += traders.iter().filter(|t| t.dividends > 0).count();
    }
    assert!(dividends > 1_000 * USD && earners > 300, "the records were put to the test: {dividends} {earners}");
    assert!(sold > 100, "the Reserve bought SOL in the sessions: {sold}");
    assert!(
        queued > 100 && liquidated > 100 && grew > 100 && redeemed > 100 && paid > 10,
        "{queued} {liquidated} {grew} {redeemed} {paid}"
    );
}

// =====================================================================
// the Reserve buys its own SOL
// =====================================================================

/// The platform runs on SOL (its saves, the SOL fee swaps hand out) and sets
/// USDC aside for it from every loss and every fee swap. Anyone may bring it
/// SOL and be paid from that, at the feed price plus a premium that is higher
/// the lower its SOL is: nobody has to run anything for it to stay funded.
#[test]
fn anyone_can_sell_the_reserve_sol_for_the_costs_it_set_aside() {
    let price = px(100);
    assert_eq!(lamports_to_usd(SOL_LAMPORTS, price).unwrap(), 100 * USD);
    let half = SOL_TARGET_LAMPORTS / 2;

    // 105% of the feed at its target, 120% when empty, evenly in between.
    assert_eq!((sol_buy_percent(SOL_TARGET_LAMPORTS), sol_buy_percent(u64::MAX), sol_buy_percent(0), sol_buy_percent(half)), (105, 105, 120, 112));
    // It sells SOL for more than it ever pays: round trips lose.
    assert!(SOL_BUY_MAX_PERCENT < FEE_SWAP_PERCENT);
    let cost = 1_020_000;
    assert!(fee_swap_price(cost, price).unwrap() > lamports_to_usd(cost, price).unwrap() * SOL_BUY_MAX_PERCENT / 100);

    let mut p = pool_with(1_000 * USD, 1_200 * USD);
    p.costs_usdc = 50 * USD;
    let mut t = trader(0, 0);

    // Half short of its target, it takes 0.1 SOL at 112%: 10 USDC of SOL for 11.2 USDC.
    let b = pool_buy_sol(&mut p, &mut t, SOL_LAMPORTS / 10, half, price).unwrap();
    assert_eq!(b, SolPurchase { lamports: SOL_LAMPORTS / 10, usd: 11_200_000, percent: 112 });
    assert_eq!((t.usdc_available, p.costs_usdc, p.sol_bought), (11_200_000, 50 * USD - 11_200_000, SOL_LAMPORTS / 10));
    assert_eq!((p.pool_usdc, p.usdp_shares, t.usdp_available), (1_200 * USD, 1_000 * USD, 0), "the pool and USDPR are not touched");

    // Offered more than it is short of: only the gap is taken.
    let b = pool_buy_sol(&mut p, &mut t, SOL_LAMPORTS, SOL_TARGET_LAMPORTS - 10_000_000, price).unwrap();
    assert_eq!((b.lamports, b.usd, b.percent), (10_000_000, 1_050_000, 105));
    // At its target it buys nothing.
    assert_eq!(pool_buy_sol(&mut p, &mut t, SOL_LAMPORTS, SOL_TARGET_LAMPORTS, price).unwrap_err(), Fault::Amount.into());

    // The costs pay for less than is offered: it takes only the SOL they pay for, here 0.05 SOL for 6 USDC at 120%.
    p.costs_usdc = 6 * USD;
    let held = t.usdc_available;
    let b = pool_buy_sol(&mut p, &mut t, SOL_LAMPORTS, 0, price).unwrap();
    assert_eq!((b.lamports, b.usd, p.costs_usdc, t.usdc_available - held), (50_000_000, 6 * USD, 0, 6 * USD));
    // With nothing set aside it buys nothing, and nothing changes.
    let before = (debug(&t), p.costs_usdc, p.sol_bought);
    assert_eq!(pool_buy_sol(&mut p, &mut t, SOL_LAMPORTS, 0, price).unwrap_err(), Fault::Amount.into());
    assert_eq!((debug(&t), p.costs_usdc, p.sol_bought), before);

    // A part payment at an awkward price never pays above the price, and takes at most one lamport too many.
    for (costs, price, spare) in [(1_234_567, px(61) + 123_456_789, 0), (999_999, px(183) + 7, half), (7_654_321, px(7) + 1, 123_456_789)] {
        p.costs_usdc = costs;
        let b = pool_buy_sol(&mut p, &mut t, 400_000_000, spare, price).unwrap();
        let fair = lamports_to_usd(b.lamports, price).unwrap() as u128 * b.percent as u128 / 100;
        assert!(b.usd as u128 <= fair, "{costs}: paid {} for SOL worth {fair}", b.usd);
        let one_less = lamports_to_usd(b.lamports - 1, price).unwrap() as u128 * b.percent as u128 / 100;
        assert!(one_less <= b.usd as u128, "{costs}: took more SOL than the payment covers");
        assert_eq!(p.costs_usdc, costs - b.usd);
    }

    // Too little to bother with, or no price: refused.
    p.costs_usdc = 50;
    assert_eq!(pool_buy_sol(&mut p, &mut t, SOL_LAMPORTS, 0, price).unwrap_err(), Fault::Amount.into());
    p.costs_usdc = 50 * USD;
    assert_eq!(pool_buy_sol(&mut p, &mut t, SOL_SELL_MIN_LAMPORTS - 1, 0, price).unwrap_err(), Fault::Amount.into());
    assert_eq!(pool_buy_sol(&mut p, &mut t, SOL_LAMPORTS, 0, 0).unwrap_err(), Fault::Oracle.into());

    // What fee swaps and losses set aside is what pays: both feed `costs_usdc`, not a bucket bound for Solana.
    let mut q = pool_with(1_000 * USD, 1_200 * USD);
    let mut payer = trader(100 * USD, 0);
    pool_fee_swap(&mut q, &mut payer, USDC, 5_000).unwrap();
    pool_allocate(&mut q, 100 * USD, 12_000).unwrap();
    assert_eq!((q.buckets[5], q.costs_usdc), (0, 5_000 + 200_000));
}

// =====================================================================
// the dividend record
// =====================================================================

/// The pool pays a dividend by raising the index, which moves nothing in any
/// account. Each account keeps the record of what its USDPR was paid, and the
/// record is exact because it is brought up before the USDPR changes.
#[test]
fn every_account_keeps_a_record_of_the_dividends_its_usdp_was_paid() {
    let (mut b, mut m, l) = (book(), registry(), limits());
    // 100,000 USDPR covered by 120,000 USDC: a fifth of a loss is the dividend.
    let mut p = pool_with(100_000 * USD, 120_000 * USD);
    assert_eq!(loss_shares(pool_cover(&p).unwrap()).0, 2_000);
    let start = p.usdp_index;

    // A holder with 1,000 USDPR whose record starts now, and one who was never touched.
    let mut holder = Trader { owner: owner(8), ..trader(0, 1_000 * USD) };
    let untouched = Trader { owner: owner(11), ..trader(0, 1_000 * USD) };
    sync_and_flip(&mut p, &mut holder, &Custody { usdp_deposited: 1_000 * USD, ..Custody::default() }).unwrap();
    assert_eq!((holder.dividends, holder.dividend_index, holder.usdp_available), (0, start, 1_000 * USD));

    // A trader with 500 USDPR stakes 100 of it at 10x and is liquidated.
    let mut loser = Trader { owner: owner(9), ..trader(0, 500 * USD) };
    let i = open_position(&mut loser, &mut m, &l, &usdp_request(true, 100, 10), q(px(100)), &mut p, 10).unwrap();
    assert_eq!((loser.dividends, loser.dividend_index, loser.usdp_available), (0, start, 400 * USD), "an open starts the record");
    let bust = loser.slots[i].bust;
    crate::logic::finalize(&mut loser, &mut b, &mut m, i, bust, REASON_LIQUIDATION, &mut p, 20).unwrap();

    // 20 USDC went to the 99,900 USDPR outside the position: 200,200,200 per share (in 1e12).
    let rise = 20 * USD as u128 * SCALE / (99_900 * USD) as u128;
    assert_eq!((p.total_rewards, (p.usdp_index - start) as u128), (20 * USD, rise));
    // The loser's 400 USDPR were paid for it, in the same instruction.
    assert_eq!((loser.dividends, loser.dividend_index), (80_080, p.usdp_index));
    // The holder was not touched: the record waits, and any reader can add the rest.
    assert_eq!((holder.dividends, holder.dividend_index), (0, start));
    assert_eq!(dividend(holder.usdp_available, holder.dividend_index, p.usdp_index), 200_200);
    sync_and_flip(&mut p, &mut holder, &Custody { usdp_deposited: 1_000 * USD, ..Custody::default() }).unwrap();
    assert_eq!((holder.dividends, holder.dividend_index), (200_200, p.usdp_index));
    // Bringing it up again adds nothing.
    settle_dividends(&mut holder, p.usdp_index);
    assert_eq!(holder.dividends, 200_200);
    // An account whose record had not started begins at nothing: what was paid before is not known.
    let mut late = untouched.clone();
    settle_dividends(&mut late, p.usdp_index);
    assert_eq!((late.dividends, late.dividend_index), (0, p.usdp_index));

    // A deposit that arrives after a dividend earns nothing from it.
    let before = p.usdp_index;
    let mut depositor = Trader { owner: owner(12), ..trader(0, 0) };
    sync_and_flip(&mut p, &mut depositor, &Custody { usdc_deposited: 5_000 * USD, ..Custody::default() }).unwrap();
    assert!(depositor.usdp_available > 0 && depositor.usdc_available == 0);
    assert_eq!((depositor.dividends, depositor.dividend_index), (0, before));

    // The holder takes half out; the next dividend is counted on what is left.
    record_withdrawal(&mut holder, USDPR, 500 * USD).unwrap();
    assert_eq!(holder.dividends, 200_200, "a withdrawal is not a dividend");
    let j = open_position(&mut loser, &mut m, &l, &usdp_request(true, 100, 10), q(px(100)), &mut p, 30).unwrap();
    let (held, at) = (loser.usdp_available, p.usdp_index);
    // Stopped out at half the stake: the other half is minted back after the index has risen.
    crate::logic::finalize(&mut loser, &mut b, &mut m, j, px(95), REASON_STOP, &mut p, 40).unwrap();
    assert!(p.usdp_index > at && loser.usdp_available > held);
    assert_eq!(loser.dividends, 80_080 + dividend(held, at, p.usdp_index), "counted on what was held before, not on what the close minted");
    assert_eq!(dividend(holder.usdp_available, holder.dividend_index, p.usdp_index), dividend(500 * USD, at, p.usdp_index));
    assert_eq!(dividend(depositor.usdp_available, depositor.dividend_index, p.usdp_index), dividend(depositor.usdp_available, at, p.usdp_index));

    // A win mints USDPR and pays no dividend.
    let (paid, index) = (loser.dividends, p.usdp_index);
    let k = open_position(&mut loser, &mut m, &l, &usdp_request(true, 100, 10), q(px(100)), &mut p, 50).unwrap();
    crate::logic::finalize(&mut loser, &mut b, &mut m, k, px(105), REASON_TAKE, &mut p, 60).unwrap();
    assert_eq!((loser.dividends, p.usdp_index), (paid, index));

    // Nobody is recorded as paid more than the pool paid.
    let all = [&holder, &loser, &depositor, &late].iter().map(|t| t.dividends + dividend(t.usdp_available, t.dividend_index, p.usdp_index)).sum::<u64>();
    assert!(all <= p.total_rewards, "{all} {}", p.total_rewards);
}

/// Every way an account's USDPR changes brings the record up first, so the
/// shares that leave are paid up to that moment and the ones that arrive are not.
#[test]
fn the_record_is_brought_up_before_usdp_is_burned_claimed_or_swapped() {
    let mut p = pool_with(100_000 * USD, 130_000 * USD);
    let start = p.usdp_index;
    let fresh = || {
        let mut t = Trader { owner: owner(8), ..trader(0, 1_000 * USD) };
        settle_dividends(&mut t, start);
        t
    };
    // The index rises by a dividend of 1,000 USDC: 1% for every USDPR.
    pool_allocate(&mut p, 2_000 * USD, 15_000).unwrap();
    let rise = p.usdp_index - start;
    assert_eq!((p.total_rewards, rise as u128), (1_000 * USD, SCALE / 100));
    let due = 10 * USD;

    let mut t = fresh();
    pool_redeem(&mut p, &mut t, 400 * USD).unwrap();
    assert_eq!((t.dividends, t.dividend_index, t.usdp_available), (due, p.usdp_index, 600 * USD), "redeem");
    // A redemption that is refused leaves the record alone too.
    let mut t = fresh();
    let before = debug(&t);
    assert!(pool_redeem(&mut p, &mut t, 1_001 * USD).is_err());
    assert_eq!(debug(&t), before);

    let mut t = fresh();
    assert!(pool_fee_swap(&mut p, &mut t, USDPR, 3 * USD).unwrap().is_some());
    assert_eq!((t.dividends, t.dividend_index), (due, p.usdp_index), "fee swap");
    let mut t = fresh();
    let before = debug(&t);
    assert_eq!(pool_fee_swap(&mut p, &mut t, USDPR, 5_000 * USD).unwrap(), None);
    assert_eq!(debug(&t), before, "a swap that is not made changes nothing");

    let mut t = fresh();
    let shares = p.owner_shares;
    assert!(shares > 0);
    pool_claim_owner(&mut p, &mut t, shares).unwrap();
    assert_eq!((t.dividends, t.dividend_index, t.usdp_available), (due, p.usdp_index, 1_000 * USD + shares), "owner claim");

    let mut t = Trader { usdc_available: 50 * USD, usdc_credited: 50 * USD, ..fresh() };
    pool_provide(&mut p, &mut t, 50 * USD).unwrap();
    assert_eq!((t.dividends, t.dividend_index), (due, p.usdp_index), "provide");

    let (mut m, l) = (registry(), limits());
    let mut t = fresh();
    open_position(&mut t, &mut m, &l, &usdp_request(true, 100, 10), q(px(100)), &mut p, 10).unwrap();
    assert_eq!((t.dividends, t.dividend_index), (due, p.usdp_index), "open");

    // Without the ledger a tick credits no deposit; the next instruction that
    // holds the pool brings the record up and then credits both kinds.
    let mut t = fresh();
    let custody = Custody { usdp_deposited: 1_300 * USD, usdc_deposited: 40 * USD, ..Custody::default() };
    t.closing = 1;
    sync_without_deposits(&mut t, &custody);
    assert_eq!((t.usdp_available, t.usdp_credited, t.usdc_credited, t.closing, t.dividend_index), (1_000 * USD, 1_000 * USD, 0, 0, start));
    sync_and_flip(&mut p, &mut t, &custody).unwrap();
    assert_eq!((t.dividends, t.dividend_index, t.usdp_credited, t.usdc_available), (due, p.usdp_index, 1_300 * USD, 0));
    assert!(t.usdp_available > 1_300 * USD, "300 USDPR credited and 40 USDC turned into USDPR");
}

/// The bytes the record took over held other things in older accounts, and a
/// ledger can be replaced: a record that cannot be one starts at nothing. It
/// never fails, whatever it holds.
#[test]
fn a_record_that_cannot_be_one_starts_at_nothing() {
    let index = SCALE as u64 + 500;
    // What devnet accounts held in these bytes before the record existed.
    for (dividends, seen) in [(0u64, 0u64), (483_524_199, 5), (45_753, 0), (7, SCALE as u64 - 1), (9, index + 1), (u64::MAX, u64::MAX)] {
        let mut t = Trader { dividends, dividend_index: seen, ..trader(0, 1_000 * USD) };
        settle_dividends(&mut t, index);
        assert_eq!((t.dividends, t.dividend_index, t.usdp_available), (0, index, 1_000 * USD), "{dividends} {seen}");
    }
    // A record at the index, or at the very first one, is a record.
    let mut t = Trader { dividends: 9, dividend_index: SCALE as u64, ..trader(0, 2 * SCALE as u64) };
    settle_dividends(&mut t, index);
    assert_eq!((t.dividends, t.dividend_index), (9 + 1_000, index));
    settle_dividends(&mut t, index);
    assert_eq!(t.dividends, 1_009);

    assert_eq!(dividend(3, 10, 10), 0);
    assert_eq!(dividend(3, 11, 10), 0, "an index never falls; if it did nothing would be owed");
    assert_eq!(dividend(SCALE as u64 - 1, 0, 1), 0, "rounded down");
    // Too much to count stays at the most there is instead of failing.
    assert_eq!(dividend(u64::MAX, SCALE as u64, u64::MAX), u64::MAX);
    let mut t = Trader { dividends: u64::MAX - 1, dividend_index: SCALE as u64, ..trader(0, u64::MAX) };
    settle_dividends(&mut t, u64::MAX);
    assert_eq!(t.dividends, u64::MAX);
}

// =====================================================================
// close account, and a new trader over a kept custody
// =====================================================================

#[test]
fn close_cashes_out_a_flat_trader_and_marks_it_for_closing() {
    let (mut b, mut m) = (book(), registry());
    // An open position refuses the close and changes nothing.
    let mut t = trader(1_000 * USD, SOL_LAMPORTS);
    let i = open_px(&mut t, &mut m, &limits(), &usdc_request(true, 100, 10), px(100), None, 0).unwrap();
    let before = debug(&t);
    assert_eq!(record_close(&mut t).unwrap_err(), Fault::Positions.into());
    assert_eq!(debug(&t), before);

    // Flat: the whole balance, USDC and SOL, moves to the withdrawn counters
    // exactly as `withdraw_all` records it, and the trader is marked.
    finalize(&mut t, &mut b, &mut m, i, px(95), REASON_MANUAL, None, 10).unwrap();
    let mut cashed_out = t.clone();
    record_withdrawal_all(&mut cashed_out).unwrap();
    assert_eq!(record_close(&mut t).unwrap(), (900 * USD, SOL_LAMPORTS + 50 * USD));
    assert!(closing(&t));
    assert_eq!(debug(&t), debug(&Trader { closing: 1, ..cashed_out }));
    assert_eq!((t.usdc_available, t.usdp_available, t.usdc_withdrawn, t.usdp_withdrawn), (0, 0, 900 * USD, SOL_LAMPORTS + 50 * USD));
    assert_er_invariant(&t);
    assert!(unsettled(&t), "the loss and the cash-out settle with the closing commit");
    // The mark is not part of the digest.
    assert_eq!(fingerprint(&Trader { closing: 0, ..t.clone() }), fingerprint(&t));

    // Nothing to cash out is fine here, unlike `withdraw_all`.
    let mut empty = trader(0, 0);
    assert!(record_withdrawal_all(&mut empty.clone()).is_err());
    assert_eq!(record_close(&mut empty).unwrap(), (0, 0));
    assert!(closing(&empty) && !unsettled(&empty));

    // The fee budget: rent, the closing commit at what it costs then, and the
    // `close_trader` action.
    assert_eq!(CLOSE_ACTION_FEE, 5_000);
    assert_eq!(close_lamports_needed(&trader(0, 0), 1_000), 1_000 + ACTION_FEE + CLOSE_ACTION_FEE);
    assert_eq!(close_lamports_needed(&Trader { commits: FREE_COMMITS, ..trader(0, 0) }, 1_000), 1_000 + SETTLE_COST + CLOSE_ACTION_FEE);
    assert_eq!(close_lamports_needed(&trader(0, 0), u64::MAX), u64::MAX);
}

#[test]
fn going_back_to_work_clears_the_closing_mark() {
    let mut m = registry();
    let custody = Custody { usdc_deposited: 100 * USD, ..Custody::default() };
    // A sync clears it (open, withdraw and the tick all sync first) ...
    let mut t = trader(100 * USD, 0);
    record_close(&mut t).unwrap();
    sync_trader(&mut t, &custody);
    assert_eq!(t.closing, 0);
    // ... and so does the open logic itself.
    let mut t = Trader { closing: 1, ..trader(100 * USD, 0) };
    open_px(&mut t, &mut m, &limits(), &usdc_request(true, 10, 2), px(100), None, 0).unwrap();
    assert_eq!(t.closing, 0);
    // A refused open changes nothing.
    let mut t = Trader { closing: 1, ..trader(100 * USD, 0) };
    assert!(open_px(&mut t, &mut m, &limits(), &usdc_request(true, 101, 2), px(100), None, 0).is_err());
    assert!(closing(&t));

    // `close_account` syncs first and marks afterwards, so its own sync does
    // not undo the mark.
    let mut t = trader(0, 0);
    sync_trader(&mut t, &custody);
    assert_eq!(record_close(&mut t).unwrap(), (100 * USD, 0));
    assert!(closing(&t));
    // Only 1 on the current layout is a mark.
    assert!(!closing(&Trader { closing: 2, ..t.clone() }));
    assert!(!closing(&Trader { layout: 0, ..t.clone() }));
}

#[test]
fn close_trader_needs_a_flat_empty_and_fully_applied_trader() {
    // A trader that traded and was cashed out by `close_account`.
    let (mut config, mut custody) = base_world(500 * USD, 0);
    let mut t = trader(500 * USD, 0);
    (t.usdc_swapped, t.usdc_available, t.usdp_available) = (100 * USD, 400 * USD, 130 * USD);
    record_close(&mut t).unwrap();

    // Until base has applied the cash-out, closing would lose it.
    assert_eq!(check_closable(&t, &custody).unwrap_err(), Fault::Unsettled.into());
    apply_snapshot(&mut config, &mut custody, &snapshot(&t)).unwrap();
    check_closable(&t, &custody).unwrap();

    // Both withdrawal counters must equal what the custody has applied.
    let unapplied: [fn(&mut Trader); 2] = [|t| t.usdc_withdrawn += 1, |t| t.usdp_withdrawn += 1];
    for mutate in unapplied {
        let mut ahead = t.clone();
        mutate(&mut ahead);
        assert_eq!(check_closable(&ahead, &custody).unwrap_err(), Fault::Unsettled.into());
    }

    // Anything left on the rollup balance or owed by the queue, or an open
    // slot, refuses first.
    for (usdc, usdp, queued) in [(1, 0, 0), (0, 1, 0), (0, 0, 1)] {
        let funded = Trader { usdc_available: usdc, usdp_available: usdp, usdc_queued: queued, ..t.clone() };
        assert_eq!(check_closable(&funded, &custody).unwrap_err(), Fault::Balance.into());
    }
    let mut open = Trader { usdc_available: 1, ..t.clone() };
    hold(&mut open, 5, 0);
    assert_eq!(check_closable(&open, &custody).unwrap_err(), Fault::Positions.into());

    // A deposit the trader was never credited with does not stand in the
    // way; it keeps the custody open.
    assert!(custody_empty(&custody, &t));
    custody.usdc_deposited += 5 * USD;
    check_closable(&t, &custody).unwrap();
    assert!(!custody_empty(&custody, &t));
}

#[test]
fn only_a_custody_that_holds_nothing_is_closed() {
    let t = Trader { usdc_credited: 9, usdp_credited: 4, ..trader(0, 0) };
    // History alone holds nothing.
    let empty = Custody {
        owner: owner(7),
        usdc_deposited: 9,
        usdp_deposited: 4,
        applied_usdc_withdrawn: 5,
        applied_usdp_withdrawn: 10,
        bump: 250,
        ..Custody::default()
    };
    assert!(custody_empty(&empty, &t));
    let holdings: [fn(&mut Custody); 4] =
        [|c| c.usdc_deposited += 1, |c| c.usdp_deposited += 1, |c| c.withdraw_due = 1, |c| c.usdp_due = 1];
    for hold in holdings {
        let mut custody = empty.clone();
        hold(&mut custody);
        assert!(!custody_empty(&custody, &t), "{custody:?}");
    }
}

/// A trader as `setup_trader` creates it over `custody`.
fn set_up(custody: &Custody) -> anchor_lang::Result<Trader> {
    let mut t = Trader { owner: custody.owner, layout: SETTLE_LAYOUT, ..Trader::default() };
    seed_trader(&mut t, custody)?;
    t.committed_fingerprint = fingerprint(&t);
    Ok(t)
}

#[test]
fn a_trader_set_up_over_a_kept_custody_continues_its_accounting() {
    // First life: deposit 500 USDC, cash everything out, close. A deposit of
    // 100 arrived after the trader last synced, so the custody is kept.
    let (mut config, mut custody) = base_world(500 * USD, 0);
    let mut first = trader(500 * USD, 0);
    (first.usdc_swapped, first.usdc_available, first.usdp_available) = (100 * USD, 400 * USD, 130 * USD);
    record_close(&mut first).unwrap();
    let out = apply_snapshot(&mut config, &mut custody, &snapshot(&first)).unwrap();
    assert_eq!((out.usdc_paid, out.usdp_minted), (400 * USD, 130 * USD));
    custody.usdc_deposited += 100 * USD;
    config.custody_usdc += 100 * USD;
    check_closable(&first, &custody).unwrap();
    assert!(!custody_empty(&custody, &first));
    keep_custody(&mut custody, &first);

    // The new trader continues the counters, with nothing available.
    let mut t = set_up(&custody).unwrap();
    assert_eq!((t.usdc_credited, t.usdc_withdrawn, t.usdp_withdrawn), (500 * USD, 400 * USD, 130 * USD));
    assert_eq!((t.usdc_available, t.usdp_available), (0, 0));
    assert!(!unsettled(&t), "a new trader counts as committed");
    // Applying it as it is sends nothing.
    assert_eq!(apply_snapshot(&mut config, &mut custody, &snapshot(&t)).unwrap(), ApplyOutcome::default());
    // The first sync credits exactly the deposit the first trader never saw.
    sync_trader(&mut t, &custody);
    assert_eq!((t.usdc_available, t.usdc_credited), (100 * USD, 600 * USD));

    // A new withdrawal is paid in full.
    record_withdrawal(&mut t, USDC, 60 * USD).unwrap();
    // Counters restarted at zero would have been credited every deposit ever
    // made, and the same withdrawal would have sent nothing.
    let mut restarted = trader(0, 0);
    sync_trader(&mut restarted, &custody);
    assert_eq!(restarted.usdc_available, 600 * USD);
    record_withdrawal(&mut restarted, USDC, 60 * USD).unwrap();
    let sent = apply_snapshot(&mut config.clone(), &mut custody.clone(), &snapshot(&restarted)).unwrap();
    assert_eq!(sent, ApplyOutcome::default());
    let out = apply_snapshot(&mut config, &mut custody, &snapshot(&t)).unwrap();
    assert_eq!((out.usdc_withdrawn, out.usdc_paid, config.custody_usdc), (60 * USD, 60 * USD, 140 * USD));

    // A custody with a withdrawal still to be sent is not set up over.
    custody.withdraw_due = 1;
    assert_eq!(set_up(&custody).unwrap_err(), Fault::Unreconciled.into());
}

// =====================================================================
// account-order contracts and snapshots
// =====================================================================

#[test]
fn tick_template_matches_tick_account_order() {
    let trader = Pubkey::new_unique();
    let custody = Pubkey::new_unique();
    let crank = Pubkey::new_unique();
    let metas = crate::accounts::Tick {
        trader,
        book: BOOK_ADDRESS,
        custody,
        markets: MARKETS_ADDRESS,
        sol_feed: SOL_FEED,
        instructions_sysvar: INSTRUCTIONS_SYSVAR,
        magic_context: MAGIC_CONTEXT,
        magic_program: MAGIC_PROGRAM,
        magic_fee_vault: MAGIC_FEE_VAULT,
        crank,
        vault: EPHEMERAL_VAULT,
        hydra_program: HYDRA_ER,
    }
    .to_account_metas(None);
    assert_eq!(metas.len(), TICK_FIXED_ACCOUNTS);
    let feeds = [FEEDS[0], FEEDS[3], oracle::feed_address(74)];
    let template = er::tick_template(&trader, &custody, &crank, &feeds).unwrap();
    assert_eq!(template.len(), TICK_FIXED_ACCOUNTS + feeds.len() + 1, "fixed head, feeds, then the shared ledger");
    assert_eq!(template[template.len() - 1], (LEDGER_ADDRESS, true));
    for (meta, (key, writable)) in metas.iter().zip(template.iter()) {
        assert_eq!(meta.pubkey, *key);
        assert_eq!(meta.is_writable, *writable, "{key}");
        assert!(!meta.is_signer, "crank templates carry no signers");
    }
    // The covered feeds follow as read-only remaining accounts, in order.
    let tail: Vec<_> = template[TICK_FIXED_ACCOUNTS..].to_vec();
    assert_eq!(tail[..feeds.len()].to_vec(), feeds.iter().map(|f| (*f, false)).collect::<Vec<_>>());
    // Each pubkey appears once, so Hydra's writability byte-match holds.
    let mut keys: Vec<_> = template.iter().map(|(k, _)| *k).collect();
    keys.sort();
    keys.dedup();
    assert_eq!(keys.len(), template.len());
    assert_eq!(crate::instruction::Tick {}.data().len(), 8);

    // A feed already in the fixed head (the SOL feed) is refused, not duplicated.
    assert!(er::tick_template(&trader, &custody, &crank, &[SOL_FEED]).is_err());
    // Hydra's 32-account limit is enforced.
    let many: Vec<_> = (0..(MAX_SCHEDULED_ACCOUNTS - TICK_FIXED_ACCOUNTS - 1) as u32).map(|i| oracle::feed_address(1_000 + i)).collect();
    assert_eq!(er::tick_template(&trader, &custody, &crank, &many).unwrap().len(), MAX_SCHEDULED_ACCOUNTS);
    let too_many: Vec<_> = (0..=(MAX_SCHEDULED_ACCOUNTS - TICK_FIXED_ACCOUNTS - 1) as u32).map(|i| oracle::feed_address(1_000 + i)).collect();
    assert!(er::tick_template(&trader, &custody, &crank, &too_many).is_err());
}

/// The registry-facing account lists the clients build from the IDL.
#[test]
fn registry_instruction_account_orders() {
    let (owner, trader, custody, crank, old_crank, feed) =
        (Pubkey::new_unique(), Pubkey::new_unique(), Pubkey::new_unique(), Pubkey::new_unique(), Pubkey::new_unique(), FEEDS[0]);
    let flags = |metas: Vec<anchor_lang::prelude::AccountMeta>| -> Vec<(Pubkey, bool, bool)> {
        metas.into_iter().map(|m| (m.pubkey, m.is_writable, m.is_signer)).collect()
    };
    let open = crate::accounts::OpenPosition {
        owner,
        trader,
        book: BOOK_ADDRESS,
        custody,
        config: CONFIG_ADDRESS,
        markets: MARKETS_ADDRESS,
        ledger: LEDGER_ADDRESS,
        oracle: feed,
        sol_oracle: SOL_FEED,
        crank,
        old_crank,
        vault: EPHEMERAL_VAULT,
        magic_program: MAGIC_PROGRAM,
        hydra_program: HYDRA_ER,
    };
    let metas = flags(open.to_account_metas(None));
    assert_eq!(metas[5], (MARKETS_ADDRESS, true, false), "markets is writable (open interest)");
    assert_eq!(metas[6], (LEDGER_ADDRESS, true, false), "the pool is written by an open with USDPR");
    assert_eq!(metas[10], (old_crank, false, false), "old_crank is read-only in the IDL");
    assert_eq!(metas[9], (crank, true, false));

    let restart = crate::accounts::RestartCrank {
        owner,
        trader,
        custody,
        markets: MARKETS_ADDRESS,
        old_crank,
        crank,
        vault: EPHEMERAL_VAULT,
        magic_program: MAGIC_PROGRAM,
        hydra_program: HYDRA_ER,
    };
    assert_eq!(flags(restart.to_account_metas(None))[3], (MARKETS_ADDRESS, false, false), "restart reads the registry");

    let admin = Pubkey::new_unique();
    let add = crate::accounts::AddMarkets { admin, book: BOOK_ADDRESS, markets: MARKETS_ADDRESS };
    assert_eq!(
        flags(add.to_account_metas(None)),
        vec![(admin, false, true), (BOOK_ADDRESS, false, false), (MARKETS_ADDRESS, true, false)],
        "the ER admin is a read-only signer, never debited"
    );
}

// =====================================================================
// oracle decoding
// =====================================================================

const NOW: i64 = 1_800_000_000;
const SLOT: u64 = 5_000;

/// A feed account body as MagicBlock writes it.
fn feed_data(key: &Pubkey, raw: i64, decimals_field: i32, publish_time: i64, posted_slot: u64, len: usize) -> Vec<u8> {
    let mut data = vec![0u8; len];
    data[..8].copy_from_slice(&oracle::ORACLE_DISCRIMINATOR);
    data[8..40].copy_from_slice(&[9u8; 32]);
    data[40] = 1;
    data[41..73].copy_from_slice(key.as_ref());
    data[73..81].copy_from_slice(&raw.to_le_bytes());
    data[89..93].copy_from_slice(&decimals_field.to_le_bytes());
    data[93..101].copy_from_slice(&publish_time.to_le_bytes());
    data[125..133].copy_from_slice(&posted_slot.to_le_bytes());
    data
}

fn market_for(lazer_id: u32, exponent: u8) -> Market {
    Market { feed: oracle::feed_address(lazer_id), lazer_id, exponent, flags: MARKET_LISTED | MARKET_OPEN, ..Market::default() }
}

fn decode_now(m: &Market, data: &[u8]) -> anchor_lang::Result<Quote> {
    oracle::decode(&m.feed, &ORACLE_PROGRAM, data, m, NOW, SLOT, oracle::MAX_ORACLE_AGE)
}

#[test]
fn decoder_reads_both_layouts_on_the_px_scale() {
    // BTC, 134 bytes, exponent 8 (live raw 5,975,427,515,636 = $59,754.27).
    let btc = market_for(1, 8);
    let data = feed_data(&btc.feed, 5_975_427_515_636, 8, NOW - 1, SLOT - 3, 134);
    let quote = decode_now(&btc, &data).unwrap();
    assert_eq!(quote, Quote { raw: 5_975_427_515_636, price: 5_975_427_515_636 * 10_000 });
    // Same price as the shared 8-decimal decoder for the launch markets.
    let shared = shared_oracle::decode(&btc.feed, &ORACLE_PROGRAM, &data, 0, NOW, SLOT).unwrap();
    assert_eq!(shared.price, quote.price);

    // A 144-byte account (10 trailing bytes) with the same offsets.
    let gold = market_for(346, 3);
    let data = feed_data(&gold.feed, 3_587_326, 3, NOW, SLOT, 144);
    assert_eq!(decode_now(&gold, &data).unwrap(), Quote { raw: 3_587_326, price: 3_587_326 * 1_000_000_000 });
    for len in [133, 135, 143, 145] {
        let mut data = feed_data(&gold.feed, 3_587_326, 3, NOW, SLOT, len.max(134));
        data.resize(len, 0);
        assert!(decode_now(&gold, &data).is_err(), "length {len}");
    }
}

#[test]
fn decoder_ignores_the_decimals_field_and_uses_the_listed_exponent() {
    // A memecoin at exponent 10 whose decimals field says 8: raw 836 x 1e2.
    let meme = market_for(152, 10);
    let data = feed_data(&meme.feed, 836, 8, NOW, SLOT, 134);
    assert_eq!(decode_now(&meme, &data).unwrap(), Quote { raw: 836, price: 83_600 });
    // A stock at exponent 5 in a 144-byte account whose field also says 8:
    // raw 42,100,000 = $421.00 => 421e12.
    let stock = market_for(1435, 5);
    let data = feed_data(&stock.feed, 42_100_000, 8, NOW, SLOT, 144);
    assert_eq!(decode_now(&stock, &data).unwrap().price, px(421));
    // Changing only the decimals field changes nothing.
    let mut other = data.clone();
    other[89..93].copy_from_slice(&(-3i32).to_le_bytes());
    assert_eq!(decode_now(&stock, &other).unwrap(), decode_now(&stock, &data).unwrap());
    // Exponent 12 is the PX scale itself; 13 is never valid.
    let px_scale = market_for(1435, 12);
    assert_eq!(decode_now(&px_scale, &data).unwrap().price, 42_100_000);
    assert!(decode_now(&market_for(1435, 13), &data).is_err());
}

#[test]
fn decoder_enforces_freshness_slot_and_price_range() {
    let m = market_for(6, 8);
    let at = |publish: i64, slot: u64, raw: i64| feed_data(&m.feed, raw, 8, publish, slot, 134);
    assert!(decode_now(&m, &at(NOW - 3, SLOT, 7_218_066_642)).is_ok(), "3 s old");
    assert!(decode_now(&m, &at(NOW - 4, SLOT, 7_218_066_642)).is_err(), "stale");
    assert!(decode_now(&m, &at(NOW + 2, SLOT, 7_218_066_642)).is_ok(), "2 s skew");
    assert!(decode_now(&m, &at(NOW + 3, SLOT, 7_218_066_642)).is_err(), "future");
    assert!(decode_now(&m, &at(0, SLOT, 7_218_066_642)).is_err(), "no publish time");
    assert!(decode_now(&m, &at(NOW, SLOT + 1, 7_218_066_642)).is_err(), "posted after this slot");
    assert!(decode_now(&m, &at(NOW, 0, 7_218_066_642)).is_err(), "never posted");
    assert!(decode_now(&m, &at(NOW, SLOT, 0)).is_err(), "zero price");
    assert!(decode_now(&m, &at(NOW, SLOT, -5)).is_err(), "negative price");
    // Listing accepts up to LISTING_MAX_AGE.
    let old = at(NOW - 60, SLOT, 7_218_066_642);
    assert!(oracle::decode(&m.feed, &ORACLE_PROGRAM, &old, &m, NOW, SLOT, LISTING_MAX_AGE).is_ok());
    let older = at(NOW - 61, SLOT, 7_218_066_642);
    assert!(oracle::decode(&m.feed, &ORACLE_PROGRAM, &older, &m, NOW, SLOT, LISTING_MAX_AGE).is_err());
    // Normalised prices stay within 1..=1e18.
    assert_eq!(oracle::scale(1, 12).unwrap(), 1);
    assert_eq!(oracle::scale(1_000_000, 0).unwrap(), oracle::MAX_PRICE);
    assert!(oracle::scale(1_000_001, 0).is_err());
    assert!(oracle::scale(u64::MAX, 2).is_err(), "overflow");
    assert!(oracle::scale(0, 8).is_err());
}

#[test]
fn decoder_rejects_wrong_key_owner_and_layout() {
    let m = market_for(1, 8);
    let data = feed_data(&m.feed, 5_975_427_515_636, 8, NOW, SLOT, 134);
    let decode = |key: &Pubkey, owner: &Pubkey, data: &[u8]| oracle::decode(key, owner, data, &m, NOW, SLOT, 3);
    assert!(decode(&m.feed, &ORACLE_PROGRAM, &data).is_ok());
    assert!(decode(&m.feed, &Pubkey::new_unique(), &data).is_err(), "owner");
    // Another real feed (ETH) passed for BTC's entry.
    let eth = FEEDS[3];
    assert!(decode(&eth, &ORACLE_PROGRAM, &feed_data(&eth, 166_048_931_515, 8, NOW, SLOT, 134)).is_err(), "key");
    // The account must name itself, be verified, and carry the discriminator.
    for (offset, what) in [(0, "discriminator"), (40, "verification"), (41, "self key")] {
        let mut corrupt = data.clone();
        corrupt[offset] ^= 1;
        assert!(decode(&m.feed, &ORACLE_PROGRAM, &corrupt).is_err(), "{what}");
    }
    // The write authority bytes are not interpreted.
    let mut authority = data.clone();
    authority[8..40].copy_from_slice(&[1u8; 32]);
    assert!(decode(&m.feed, &ORACLE_PROGRAM, &authority).is_ok());
}

#[test]
fn feed_address_spells_the_lazer_id_in_decimal() {
    let mut buf = [0u8; 10];
    assert_eq!(oracle::decimal(0, &mut buf), b"0");
    assert_eq!(oracle::decimal(66, &mut buf), b"66");
    assert_eq!(oracle::decimal(3_441, &mut buf), b"3441");
    assert_eq!(oracle::decimal(u32::MAX, &mut buf), b"4294967295");
    let expected = Pubkey::find_program_address(&[b"price_feed", b"pyth-lazer", b"3441"], &ORACLE_PROGRAM).0;
    assert_eq!(oracle::feed_address(3_441), expected);
}

// =====================================================================
// precision and leverage
// =====================================================================

#[test]
fn precision_rule_needs_a_hundred_ticks_per_bust() {
    assert!(check_precision(100_000, 1_000).is_ok(), "1000x needs 100,000 ticks");
    assert!(check_precision(99_999, 1_000).is_err());
    assert!(check_precision(100, 1).is_ok());
    assert!(check_precision(99, 1).is_err());
    assert_eq!(precision_leverage_cap(250), 2, "BABYDOGE-like raw 250");
    assert_eq!(precision_leverage_cap(71), 0, "SATS-like raw 71 is not listable");
    assert_eq!(precision_leverage_cap(836), 8);

    assert_eq!(effective_max_leverage(100, 0), 100);
    assert_eq!(effective_max_leverage(100, 20), 20);
    assert_eq!(effective_max_leverage(50, 200), 50);
}

#[test]
fn open_applies_market_leverage_cap_and_precision() {
    let mut m = registry();
    let l = Limits { max_leverage: 1_000, ..limits() };
    // A coarse feed: exponent 10, raw 836 ticks.
    let new = NewMarket { lazer_id: 152, exponent: 10, max_leverage: 0, oi_cap: 0 };
    let idx = add_market(&mut m, &new, oracle::feed_address(152), 836).unwrap();
    assert_eq!(idx, 4);
    let coarse = Quote { raw: 836, price: 83_600 };
    let req = |leverage| OpenRequest { market: idx, ..usdc_request(true, 10, leverage) };
    assert!(open_position(&mut trader(1_000 * USD, 0), &mut m, &l, &req(8), coarse, &mut spare_pool(), 0).is_ok());
    let err = open_position(&mut trader(1_000 * USD, 0), &mut m, &l, &req(9), coarse, &mut spare_pool(), 0).unwrap_err();
    assert_eq!(err, Fault::Precision.into());

    // The registry's own cap applies below Config.max_leverage.
    set_market(&mut m, 0, MARKET_LISTED | MARKET_OPEN, 50, 0).unwrap();
    assert!(open_px(&mut trader(1_000 * USD, 0), &mut m, &l, &usdc_request(true, 10, 50), px(100), None, 0).is_ok());
    let err = open_px(&mut trader(1_000 * USD, 0), &mut m, &l, &usdc_request(true, 10, 51), px(100), None, 0).unwrap_err();
    assert_eq!(err, Fault::Leverage.into());

    // A closed (not OPEN) market refuses new entries.
    set_market(&mut m, 0, MARKET_LISTED, 0, 0).unwrap();
    let err = open_px(&mut trader(1_000 * USD, 0), &mut m, &l, &usdc_request(true, 10, 2), px(100), None, 0).unwrap_err();
    assert_eq!(err, Fault::Market.into());
}

// =====================================================================
// registry rules
// =====================================================================

#[test]
fn add_market_appends_listed_open_entries_in_order() {
    let m = registry();
    assert_eq!(m.count, 4);
    for (i, lazer_id) in LAUNCH_LAZER_IDS.into_iter().enumerate() {
        let e = m.entries[i];
        assert_eq!((e.feed, e.lazer_id, e.exponent, e.flags), (FEEDS[i], lazer_id, 8, MARKET_LISTED | MARKET_OPEN));
        assert_eq!((e.oi_long, e.oi_short, e.oi_cap, e.max_leverage), (0, 0, 0, 0));
    }
    assert_eq!(m.listed(SOL_MARKET).unwrap().feed, SOL_FEED, "index 2 stays SOL");
    assert!(m.listed(4).is_none());
}

#[test]
fn add_market_refuses_duplicates_coarse_feeds_and_bad_params() {
    let mut m = registry();
    let feed = oracle::feed_address(74);
    let new = NewMarket { lazer_id: 74, exponent: 8, max_leverage: 5, oi_cap: 9 * USD };
    let before = m.entries[4];
    assert_eq!(add_market(&mut m, &new, feed, 99).unwrap_err(), Fault::Precision.into(), "raw below 100");
    assert_eq!(add_market(&mut m, &NewMarket { exponent: 13, ..new }, feed, 511).unwrap_err(), Fault::Params.into());
    assert_eq!(add_market(&mut m, &NewMarket { max_leverage: 1_001, ..new }, feed, 511).unwrap_err(), Fault::Params.into());
    assert_eq!((m.count, m.entries[4]), (4, before), "refusals change nothing");

    assert_eq!(add_market(&mut m, &new, feed, 511).unwrap(), 4);
    assert_eq!((m.entries[4].oi_cap, m.entries[4].max_leverage), (9 * USD, 5));
    assert_eq!(add_market(&mut m, &new, feed, 511).unwrap_err(), Fault::Market.into(), "already listed");
    let btc_again = NewMarket { lazer_id: 1, ..new };
    assert_eq!(add_market(&mut m, &btc_again, FEEDS[0], 1_000).unwrap_err(), Fault::Market.into());

    // Full registry: 256 entries, then no more.
    let mut full = registry();
    for id in 4..MAX_MARKETS as u32 {
        add_market(&mut full, &NewMarket { lazer_id: 10_000 + id, ..new }, Pubkey::new_unique(), 1_000).unwrap();
    }
    assert_eq!(full.count as usize, MAX_MARKETS);
    assert!(full.listed(255).is_some());
    let one_more = NewMarket { lazer_id: 99_999, ..new };
    assert_eq!(add_market(&mut full, &one_more, Pubkey::new_unique(), 1_000).unwrap_err(), Fault::Market.into());
}

#[test]
fn launch_markets_must_be_listed_first_and_in_order() {
    let new = |lazer_id| NewMarket { lazer_id, exponent: 8, max_leverage: 0, oi_cap: 0 };
    let mut m = zeroed_markets();
    // ETH first, or anything else, is refused until BTC, ZEC, SOL, ETH are in.
    assert_eq!(add_market(&mut m, &new(2), FEEDS[3], 1_000).unwrap_err(), Fault::Market.into());
    assert_eq!(add_market(&mut m, &new(74), oracle::feed_address(74), 1_000).unwrap_err(), Fault::Market.into());
    assert_eq!(add_market(&mut m, &new(1), FEEDS[0], 1_000).unwrap(), 0);
    assert_eq!(add_market(&mut m, &new(66), FEEDS[1], 1_000).unwrap(), 1);
    assert_eq!(add_market(&mut m, &new(2), FEEDS[3], 1_000).unwrap_err(), Fault::Market.into(), "SOL must be index 2");
    assert_eq!(add_market(&mut m, &new(6), SOL_FEED, 1_000).unwrap(), SOL_MARKET);
    assert_eq!(add_market(&mut m, &new(2), FEEDS[3], 1_000).unwrap(), 3);
    assert_eq!(add_market(&mut m, &new(74), oracle::feed_address(74), 1_000).unwrap(), 4, "any order after the four");
}

#[test]
fn set_market_keeps_listed_and_validates() {
    let mut m = registry();
    set_market(&mut m, 3, MARKET_LISTED, 20, 7 * USD).unwrap();
    let e = m.entries[3];
    assert_eq!((e.flags, e.max_leverage, e.oi_cap, e.lazer_id, e.feed), (MARKET_LISTED, 20, 7 * USD, 2, FEEDS[3]));
    assert!(!e.open() && e.listed());
    set_market(&mut m, 3, MARKET_LISTED | MARKET_OPEN, 0, 0).unwrap();
    assert!(m.entries[3].open());

    assert_eq!(set_market(&mut m, 3, MARKET_OPEN, 0, 0).unwrap_err(), Fault::Params.into(), "cannot clear LISTED");
    assert_eq!(set_market(&mut m, 3, 0, 0, 0).unwrap_err(), Fault::Params.into());
    assert_eq!(set_market(&mut m, 3, MARKET_LISTED | 16, 0, 0).unwrap_err(), Fault::Params.into(), "unknown flag");
    assert_eq!(set_market(&mut m, 3, MARKET_LISTED, 1_001, 0).unwrap_err(), Fault::Params.into());
    assert_eq!(set_market(&mut m, 4, MARKET_LISTED, 0, 0).unwrap_err(), Fault::Market.into(), "not listed yet");

    // VOID only on a market frozen to new entries, and it can be cleared again.
    let flags = MARKET_LISTED | MARKET_OPEN | MARKET_VOID;
    assert_eq!(set_market(&mut m, 3, flags, 0, 0).unwrap_err(), Fault::Params.into(), "VOID needs OPEN clear");
    assert!(m.entries[3].open() && !voided(&m, 3), "refusal changes nothing");
    set_market(&mut m, 3, MARKET_LISTED | MARKET_VOID, 0, 0).unwrap();
    assert!(voided(&m, 3) && m.entries[3].void() && !m.entries[3].open());
    assert_eq!(tradable_market(&m, 3).unwrap_err(), Fault::Market.into());
    set_market(&mut m, 3, MARKET_LISTED | MARKET_OPEN, 0, 0).unwrap();
    assert!(!voided(&m, 3) && m.entries[3].open());
    assert!(!voided(&m, 200), "unlisted index");
}

#[test]
fn a_voided_market_settles_every_slot_at_entry_without_profit_or_loss() {
    let mut b = book();
    let mut m = registry();
    let l = limits();
    let mut t = trader(1_000 * USD, 500 * USD);
    let long = open_px(&mut t, &mut m, &l, &usdc_request(true, 100, 10), px(100), None, 0).unwrap();
    let short = open_px(&mut t, &mut m, &l, &usdp_request(false, 150, 10), px(100), None, 0).unwrap();
    assert_eq!((m.entries[0].oi_long, m.entries[0].oi_short), (1_000 * USD, 1_500 * USD));

    // REASON_VOID is refused while the market is not voided.
    let err = finalize(&mut t, &mut b, &mut m, long, px(100), REASON_VOID, None, 1).unwrap_err();
    assert_eq!(err, Fault::Market.into());
    set_market(&mut m, 0, MARKET_LISTED | MARKET_VOID, 0, 0).unwrap();

    // Settled at entry whatever the last price: margin back, nothing won or lost, no hold rule.
    let entry = t.slots[long].entry;
    let closed = finalize(&mut t, &mut b, &mut m, long, entry, REASON_VOID, None, 1).unwrap();
    assert_eq!((closed.profit, closed.record.pnl_usd, closed.record.reason), (0, 0, REASON_VOID));
    assert_eq!((t.usdc_available, t.usdp_available, t.usdp_lost), (900 * USD, 450 * USD, 0), "the margin comes back, in USDPR");
    // A USDPR-backed slot gets its USDPR margin back.
    let entry = t.slots[short].entry;
    let closed = finalize(&mut t, &mut b, &mut m, short, entry, REASON_VOID, None, 1).unwrap();
    assert_eq!((closed.record.pnl_usd, closed.lazer_id), (0, 1));
    assert_eq!((t.usdp_available, t.usdp_lost, t.usdc_swapped), (600 * USD, 0, 100 * USD));
    assert_eq!((m.entries[0].oi_long, m.entries[0].oi_short), (0, 0), "open interest comes off");
    assert_eq!((t.trades, t.wins, t.realized_pnl_usd, t.usdp_won), (2, 0, 0, 0));
    assert!(!unsettled(&t), "results are final on the rollup: nothing for base");
    assert_eq!(open_count(&t), 0);
    assert_er_invariant(&t);
}

#[test]
fn open_interest_lives_in_the_registry_not_the_book() {
    let mut m = registry();
    let mut b = book();
    let mut t = trader(1_000 * USD, 0);
    let eth = OpenRequest { market: 3, ..usdc_request(false, 100, 10) };
    let i = open_px(&mut t, &mut m, &limits(), &eth, px(100), None, 0).unwrap();
    assert_eq!(m.entries[3].oi_short, 1_000 * USD);
    m.entries[3].oi_cap = 1_500 * USD;
    assert_eq!(open_px(&mut t, &mut m, &limits(), &eth, px(100), None, 0).unwrap_err(), Fault::OpenInterest.into());
    let closed = finalize(&mut t, &mut b, &mut m, i, px(99), REASON_MANUAL, None, 10).unwrap();
    assert_eq!((closed.record.market, closed.lazer_id), (3, 2));
    assert_eq!(m.entries[3].oi_short, 0);
    assert_eq!((b.oi_long, b.oi_short, b.oi_cap), ([0; 3], [0; 4], [0; 4]), "legacy Book arrays untouched");
}

#[test]
fn every_open_adds_its_leveraged_size_to_the_books_total_volume() {
    let mut b = book();
    assert_eq!(b.total_volume, 0);
    count_volume(&mut b, 10 * USD, 100);
    count_volume(&mut b, 250 * USD, 4);
    assert_eq!(b.total_volume, 2_000 * USD, "10 at 100x and 250 at 4x");
    // Closing counts nothing: the volume is what was opened.
    let (mut t, mut m) = (trader(1_000 * USD, 0), registry());
    let i = open_px(&mut t, &mut m, &limits(), &usdc_request(true, 100, 10), px(100), None, 0).unwrap();
    finalize(&mut t, &mut b, &mut m, i, px(101), REASON_MANUAL, None, 10).unwrap();
    assert_eq!((b.total_volume, b.total_trades), (2_000 * USD, 1));
    // It is a count for display: at the end of its range it stops, and never fails an open.
    b.total_volume = u64::MAX - 5;
    count_volume(&mut b, u64::MAX, 1_000);
    assert_eq!(b.total_volume, u64::MAX);
    // The field sits where the first legacy open-interest entry was: the Book keeps its size and
    // every other field its place.
    assert_eq!(std::mem::offset_of!(Book, total_volume), 32);
    assert_eq!(std::mem::offset_of!(Book, oi_short), 32 + 8 * LEGACY_BOOK_MARKETS);
}

// =====================================================================
// crank coverage
// =====================================================================

fn hold(t: &mut Trader, slot: usize, market: u8) {
    t.slots[slot] = Slot { state: SLOT_OPEN, market, ..open_slot(true) };
}

#[test]
fn crank_coverage_decides_who_creates_or_replaces() {
    let mut t = trader(0, 0);
    // No crank: any open creates one.
    assert!(crank_change_needed(&t, 0));
    t.crank_active = true;
    t.crank_generation = next_crank_generation(3);
    // Active crank but flat: it covers nothing, so the open replaces it.
    assert!(crank_change_needed(&t, 0));
    hold(&mut t, 0, 0);
    // Another open slot holds the market: covered, crank left alone.
    assert!(!crank_change_needed(&t, 0));
    // A different market: replace.
    assert!(crank_change_needed(&t, 7));
    hold(&mut t, 3, 7);
    assert!(!crank_change_needed(&t, 7) && !crank_change_needed(&t, 0));
    // A close only removes slots, so coverage of the rest still holds.
    t.slots[0] = Slot::default();
    assert!(!crank_change_needed(&t, 7));
    assert!(crank_change_needed(&t, 0), "market 0 no longer held");
    // Inactive crank always needs a new one, even when the market is held.
    t.crank_active = false;
    assert!(crank_change_needed(&t, 7));
}

#[test]
fn a_crank_from_before_the_upgrade_is_replaced_by_any_open() {
    // The four-market program counted generations from 0 without the mark.
    let mut t = trader(0, 0);
    hold(&mut t, 0, 0);
    (t.crank_active, t.crank_generation) = (true, 5);
    assert!(!crank_template_current(&t));
    assert!(crank_change_needed(&t, 0), "held market, but the old 14-account template fails every tick");
    // Every crank this version creates carries the mark; the seed generation still advances.
    t.crank_generation = next_crank_generation(t.crank_generation);
    assert_eq!(t.crank_generation, 6 | CRANK_TEMPLATE_V2);
    assert!(crank_template_current(&t) && !crank_change_needed(&t, 0));
    assert_eq!(next_crank_generation(6 | CRANK_TEMPLATE_V2), 7 | CRANK_TEMPLATE_V2);
    assert_eq!(next_crank_generation(u32::MAX), CRANK_TEMPLATE_V2, "wraps and stays marked");
    // Distinct seeds: the first marked generation never reuses an old crank PDA.
    assert_ne!(crank_seed(&t.owner, 6 | CRANK_TEMPLATE_V2), crank_seed(&t.owner, 6));
}

#[test]
fn covered_feeds_are_distinct_listed_and_skip_the_sol_feed() {
    let mut m = registry();
    for id in [74u32, 152, 1435, 3441] {
        add_market(&mut m, &NewMarket { lazer_id: id, exponent: 8, max_leverage: 0, oi_cap: 0 }, oracle::feed_address(id), 1_000).unwrap();
    }
    let mut t = trader(0, 0);
    assert!(covered_feeds(&t, &m).is_empty());
    // SOL twice, BTC twice, three others, and one slot in an unlisted market.
    for (slot, market) in [(0, 2u8), (1, 0), (2, 2), (3, 4), (4, 0), (5, 5), (6, 7), (7, 200)] {
        hold(&mut t, slot, market);
    }
    let feeds = covered_feeds(&t, &m);
    assert_eq!(feeds, vec![FEEDS[0], oracle::feed_address(74), oracle::feed_address(152), oracle::feed_address(3441)]);
    let template = er::tick_template(&t.owner, &Pubkey::new_unique(), &Pubkey::new_unique(), &feeds).unwrap();
    assert_eq!(template.len(), TICK_FIXED_ACCOUNTS + 4 + 1);
    assert!(template.iter().filter(|(k, _)| *k == SOL_FEED).count() == 1, "SOL feed only in the fixed head");

    // Worst case: 8 distinct non-SOL markets stay within Hydra's limit.
    let mut t = trader(0, 0);
    for (slot, market) in [0u8, 1, 3, 4, 5, 6, 7].into_iter().enumerate() {
        hold(&mut t, slot, market);
    }
    add_market(&mut m, &NewMarket { lazer_id: 9, exponent: 8, max_leverage: 0, oi_cap: 0 }, oracle::feed_address(9), 1_000).unwrap();
    hold(&mut t, 7, 8);
    let feeds = covered_feeds(&t, &m);
    assert_eq!(feeds.len(), MAX_SLOTS);
    let template = er::tick_template(&t.owner, &Pubkey::new_unique(), &Pubkey::new_unique(), &feeds).unwrap();
    assert_eq!(template.len(), TICK_FIXED_ACCOUNTS + MAX_SLOTS + 1);
    assert!(TICK_FIXED_ACCOUNTS + MAX_SLOTS <= MAX_SCHEDULED_ACCOUNTS);
}

#[test]
fn apply_metas_match_apply_account_order() {
    let (trader, owner_key, owner_usdc, custody) =
        (Pubkey::new_unique(), Pubkey::new_unique(), Pubkey::new_unique(), Pubkey::new_unique());
    let action = er::apply_metas(&trader, &owner_key, &owner_usdc, &custody);
    // USDPR is minted to the owner's associated Token-2022 account.
    let owner_usdp = Pubkey::find_program_address(
        &[owner_key.as_ref(), TOKEN_2022.as_ref(), USDPR_MINT.as_ref()],
        &anchor_spl::associated_token::ID,
    )
    .0;
    let metas = crate::accounts::Apply {
        config: CONFIG_ADDRESS,
        custody,
        trader,
        usdc_vault: USDC_VAULT_ADDRESS,
        owner_usdc,
        usdp_mint: USDPR_MINT,
        owner_usdp,
        token_program: anchor_spl::token::ID,
        token_2022: TOKEN_2022,
    }
    .to_account_metas(None);
    assert_eq!(metas.len(), action.len());
    for (meta, short) in metas.iter().zip(action.iter()) {
        assert_eq!((meta.pubkey, meta.is_writable), (short.pubkey, short.is_writable));
        assert!(!meta.is_signer, "apply is permissionless");
    }
}

#[test]
fn close_trader_metas_match_close_trader_account_order() {
    let (trader, owner_key, custody) = (Pubkey::new_unique(), Pubkey::new_unique(), Pubkey::new_unique());
    let metas = crate::accounts::CloseTrader { config: CONFIG_ADDRESS, custody, trader, owner: owner_key }.to_account_metas(None);
    let action = er::close_trader_metas(&trader, &owner_key, &custody);
    assert_eq!(metas.len(), action.len());
    for (meta, short) in metas.iter().zip(action.iter()) {
        assert_eq!((meta.pubkey, meta.is_writable), (short.pubkey, short.is_writable));
        assert!(!meta.is_signer, "the action carries no signer; the owner signs only to close by hand");
    }
    assert!(!action[0].is_writable, "the config is only read");
    assert_eq!(crate::instruction::CloseTrader {}.data().len(), 8);
}

/// `close_account` is a cash-out that also cancels the crank: the accounts of
/// `withdraw`, then the three the cancel needs.
#[test]
fn close_account_takes_the_withdraw_accounts_then_the_crank() {
    let (owner, trader, custody, crank) = (Pubkey::new_unique(), Pubkey::new_unique(), Pubkey::new_unique(), Pubkey::new_unique());
    let flags = |metas: Vec<anchor_lang::prelude::AccountMeta>| -> Vec<(Pubkey, bool, bool)> {
        metas.into_iter().map(|m| (m.pubkey, m.is_writable, m.is_signer)).collect()
    };
    let withdraw = crate::accounts::Withdraw {
        owner,
        trader,
        custody,
        magic_context: MAGIC_CONTEXT,
        magic_program: MAGIC_PROGRAM,
        magic_fee_vault: MAGIC_FEE_VAULT,
        ledger: LEDGER_ADDRESS,
    };
    let close = crate::accounts::CloseAccount {
        owner,
        trader,
        custody,
        magic_context: MAGIC_CONTEXT,
        magic_program: MAGIC_PROGRAM,
        magic_fee_vault: MAGIC_FEE_VAULT,
        crank,
        vault: EPHEMERAL_VAULT,
        hydra_program: HYDRA_ER,
        ledger: LEDGER_ADDRESS,
    };
    let (withdraw, close) = (flags(withdraw.to_account_metas(None)), flags(close.to_account_metas(None)));
    // The first six are the same; `withdraw` then reads the ledger (what USDPR is worth, for
    // its minimum), `close_account` names what the cancel needs.
    assert_eq!(close[..6], withdraw[..6]);
    assert_eq!(withdraw[6..], [(LEDGER_ADDRESS, true, false)]);
    assert_eq!(
        close[6..],
        [(crank, false, false), (EPHEMERAL_VAULT, true, false), (HYDRA_ER, false, false), (LEDGER_ADDRESS, true, false)],
        "the crank is read-only in the IDL, like old_crank in open"
    );
    assert_eq!((close[0], close[1]), ((owner, false, true), (trader, true, false)));
}

#[test]
fn snapshot_decodes_the_trader_prefix() {
    let mut t = trader(11, 22);
    t.owner_usdc = owner(3);
    t.usdc_mint = owner(4);
    t.crank = owner(5);
    t.bump = 254;
    t.crank_generation = 9;
    t.crank_active = true;
    (t.dividends, t.usdp_lost, t.usdc_withdrawn, t.usdp_withdrawn, t.usdc_swapped, t.usdp_won) = (1, 2, 3, 4, 5, 6);
    (t.commits, t.dirty_since, t.last_activity_ts, t.dividend_index) = (7, 8, 9, 77);
    (t.closing, t.relayed_at) = (1, 10);
    t.slots[0] = open_slot(true);
    t.realized_pnl_usd = -5;

    let s = snapshot(&t);
    assert_eq!((s.owner, s.usdc_mint, s.owner_usdc, s.crank), (t.owner, t.usdc_mint, t.owner_usdc, t.crank));
    assert_eq!((s.bump, s.crank_generation, s.crank_active), (254, 9, true));
    assert_eq!((s.usdc_credited, s.usdp_credited, s.usdc_available, s.usdp_available), (11, 22, 11, 22));
    assert_eq!((s.dividends, s.usdp_lost, s.usdc_withdrawn, s.usdp_withdrawn, s.usdc_swapped), (1, 2, 3, 4, 5));
    assert_eq!((s.usdp_won, s.layout, s.winnings()), (6, SETTLE_LAYOUT, 6));

    let mut data = Vec::new();
    t.try_serialize(&mut data).unwrap();
    data[0] ^= 1;
    assert!(TraderSnapshot::decode(&data).is_err(), "discriminator");
    assert!(TraderSnapshot::decode(&data[..8]).is_err());
}

/// A close never shares a transaction with a request to MagicBlock: a tick
/// that closed something leaves the ledger's save to the next one.
#[test]
fn a_tick_that_closes_a_position_never_also_asks_for_a_save() {
    assert!(tick_may_save(0, true, true));
    assert!(!tick_may_save(1, true, true), "a liquidation, stop or take profit happened in this transaction");
    assert!(!tick_may_save(8, true, true));
    assert!(!tick_may_save(0, false, true), "nothing due");
    assert!(!tick_may_save(0, true, false), "saved a moment ago");
    // The save is not lost: it is still due, so the crank stays for the next tick.
    assert!(!tick_may_cancel(0, false, true, 0));

    // `fund_courier` takes the accounts of `swap_fee`, then the courier.
    let (owner, trader, custody, courier) = (Pubkey::new_unique(), Pubkey::new_unique(), Pubkey::new_unique(), Pubkey::new_unique());
    let keys = |metas: Vec<anchor_lang::prelude::AccountMeta>| -> Vec<(Pubkey, bool, bool)> {
        metas.into_iter().map(|m| (m.pubkey, m.is_writable, m.is_signer)).collect()
    };
    let swap = keys(
        crate::accounts::SwapFee { owner, trader, custody, markets: MARKETS_ADDRESS, sol_oracle: SOL_FEED, ledger: LEDGER_ADDRESS }
            .to_account_metas(None),
    );
    let fund = keys(
        crate::accounts::FundCourier { owner, trader, custody, markets: MARKETS_ADDRESS, sol_oracle: SOL_FEED, ledger: LEDGER_ADDRESS, courier }
            .to_account_metas(None),
    );
    assert_eq!(fund[..6], swap[..]);
    assert_eq!(fund[6..], [(courier, true, false)]);
}

#[test]
fn crank_cancels_only_on_a_quiet_tick() {
    assert!(tick_may_cancel(0, false, false, 0));
    assert!(!tick_may_cancel(1, false, false, 0), "closed a slot this tick");
    assert!(!tick_may_cancel(0, true, false, 0), "committed this tick");
    assert!(!tick_may_cancel(0, false, true, 0), "unsettled win or loss");
    assert!(!tick_may_cancel(0, false, false, 1), "open slot");
}

#[test]
fn a_commit_needs_its_own_cost_and_nothing_is_reserved_for_later() {
    assert_eq!(ACTION_FEE, 20_000);
    assert_eq!(SETTLE_COST, LIVE_COMMIT_FEE + ACTION_FEE);

    // The first 25 commits of an account cost the action alone; later ones
    // the live commit fee too.
    let fresh = trader(1_000 * USD, 0);
    assert_eq!((settle_cost(&fresh, 0), settle_cost(&fresh, 1), settle_cost(&fresh, 25)), (0, ACTION_FEE, 25 * ACTION_FEE));
    assert_eq!(settle_cost(&fresh, 26), 25 * ACTION_FEE + SETTLE_COST);
    let almost = Trader { commits: FREE_COMMITS - 1, ..fresh.clone() };
    assert_eq!((settle_cost(&almost, 1), settle_cost(&almost, 2)), (ACTION_FEE, ACTION_FEE + SETTLE_COST));
    let used = Trader { commits: FREE_COMMITS, ..fresh.clone() };
    assert_eq!((settle_cost(&used, 1), settle_cost(&used, 3)), (SETTLE_COST, 3 * SETTLE_COST));
    assert_eq!(settle_cost(&Trader { commits: u64::MAX, ..fresh.clone() }, u64::MAX), u64::MAX);
    assert_eq!(settle_lamports_needed(&fresh, 1_000, 0), 1_000, "opening needs only the rent to stay covered");
    assert_eq!(settle_lamports_needed(&fresh, 1_000, 1), 1_000 + ACTION_FEE);
    assert_eq!(settle_lamports_needed(&used, 1_000, 2), 1_000 + 2 * SETTLE_COST);
    assert_eq!(settle_lamports_needed(&used, u64::MAX, 1), u64::MAX);

    // A withdrawal needs its own commit, whatever is open and whatever stays
    // in the balance: results are final on the rollup, and a later cash-out
    // brings its own fee.
    let (mut b, mut m) = (book(), registry());
    let mut t = trader(1_000 * USD, SOL_LAMPORTS);
    assert_eq!((tick_settlements(&t), withdraw_settlements(&t)), (1, 1));
    let i = open_px(&mut t, &mut m, &limits(), &usdc_request(true, 100, 10), px(100), None, 0).unwrap();
    open_px(&mut t, &mut m, &limits(), &usdc_request(true, 100, 10), px(100), None, 0).unwrap();
    record_withdrawal(&mut t, USDC, USD).unwrap();
    assert_eq!((tick_settlements(&t), withdraw_settlements(&t)), (1, 1), "two positions open");
    finalize(&mut t, &mut b, &mut m, i, px(95), REASON_MANUAL, None, 10).unwrap();
    assert_eq!(withdraw_settlements(&t), 1);

    // `withdraw_all` empties both currencies in one commit.
    let mut t = trader(1_000 * USD, SOL_LAMPORTS);
    assert_eq!(record_withdrawal_all(&mut t).unwrap(), (1_000 * USD, SOL_LAMPORTS));
    assert_eq!((t.usdc_available, t.usdp_available, t.usdc_withdrawn, t.usdp_withdrawn), (0, 0, 1_000 * USD, SOL_LAMPORTS));
    assert_eq!(withdraw_settlements(&t), 1);
    assert_er_invariant(&t);
    assert!(record_withdrawal_all(&mut t).is_err(), "nothing left");

    // The minimum setup credit: a crank's rent with room and the actions of
    // a few free withdrawals. Far below one paid commit.
    assert_eq!(MIN_TRADER_CREDIT, 160_000);
    assert!(MIN_TRADER_CREDIT >= 2 * 23_008 + 5 * ACTION_FEE && MIN_TRADER_CREDIT < SETTLE_COST);
}

#[test]
fn crank_seed_is_deterministic_per_trader_and_generation() {
    let (a, b) = (owner(1), owner(2));
    assert_eq!(crank_seed(&a, 0), crank_seed(&a, 0));
    assert_ne!(crank_seed(&a, 0), crank_seed(&a, 1));
    assert_ne!(crank_seed(&a, 0), crank_seed(&b, 0));
    let expected = solana_sha256_hasher::hashv(&[b"paperacid-crank", a.as_ref(), &3u32.to_le_bytes()]).to_bytes();
    assert_eq!(crank_seed(&a, 3), expected);
    let seed = crank_seed(&a, 0);
    assert_ne!(er::crank_address(&a, &seed), er::crank_address(&b, &seed));
}

#[test]
fn a_session_market_opens_only_while_its_price_is_seen_moving() {
    let mut t = Trader { layout: SETTLE_LAYOUT, ..Trader::default() };
    // No watch, a watch of another market, or an unchanged price: refused.
    assert!(logic::check_live(&t, 7, 100, 1_000).is_err());
    logic::record_watch(&mut t, 8, 100, 1_000);
    assert!(logic::check_live(&t, 7, 101, 1_010).is_err());
    logic::record_watch(&mut t, 7, 100, 1_000);
    assert!(logic::check_live(&t, 7, 100, 1_010).is_err(), "the price has not moved: the market is closed");
    // The price moved after the watch: the market is trading.
    assert!(logic::check_live(&t, 7, 101, 1_010).is_ok());
    assert!(logic::check_live(&t, 7, 99, 1_000 + LIVE_SECONDS).is_ok());
    // A watch that is too old, or from the future, proves nothing.
    assert!(logic::check_live(&t, 7, 101, 1_001 + LIVE_SECONDS).is_err());
    assert!(logic::check_live(&t, 7, 101, 999).is_err());
    // A trader not yet on this layout has no watch.
    t.layout = 0;
    assert!(logic::check_live(&t, 7, 101, 1_010).is_err());
}

#[test]
fn a_position_is_closed_once_its_session_market_stops() {
    let mut t = Trader { layout: SETTLE_LAYOUT, ..Trader::default() };
    t.slot_price[2] = 100;
    t.slot_changed[2] = 1_000;
    // Moving price: never stopped, and the clock restarts at every change.
    assert!(!logic::slot_stopped(&mut t, 2, 101, 1_050));
    assert_eq!((t.slot_price[2], t.slot_changed[2]), (101, 1_050));
    assert!(!logic::slot_stopped(&mut t, 2, 101, 1_050 + STOP_SECONDS));
    // The same clock decides for a feed that has gone silent.
    assert!(!logic::slot_silent(&t, 2, 1_050 + STOP_SECONDS));
    assert!(logic::slot_silent(&t, 2, 1_051 + STOP_SECONDS));
    assert!(!logic::slot_silent(&t, 3, 1_051 + STOP_SECONDS), "a slot that never saw a price");
    // Unchanged for longer than STOP_SECONDS: stopped.
    assert!(logic::slot_stopped(&mut t, 2, 101, 1_051 + STOP_SECONDS));
    // It moves again: live again.
    assert!(!logic::slot_stopped(&mut t, 2, 102, 1_060 + STOP_SECONDS));
}

#[test]
fn the_session_flag_is_an_accepted_market_flag() {
    let mut markets = zeroed_markets();
    markets.count = 1;
    markets.entries[0].flags = MARKET_LISTED | MARKET_OPEN;
    logic::set_market(&mut markets, 0, MARKET_LISTED | MARKET_OPEN | MARKET_SESSION, 5, 0).unwrap();
    assert!(logic::session(&markets, 0));
    assert!(!logic::session(&markets, 1));
    // A later call without the bit (closing the market) keeps it.
    logic::set_market(&mut markets, 0, MARKET_LISTED, 5, 0).unwrap();
    assert!(logic::session(&markets, 0));
    assert!(logic::set_market(&mut markets, 0, MARKET_LISTED | 16, 5, 0).is_err());
}

fn zeroed_ledger() -> Box<Ledger> {
    Box::new(bytemuck::Zeroable::zeroed())
}

#[test]
fn the_shared_ledger_backs_up_balances_and_is_saved_when_losses_are_worth_two_sol() {
    let mut ledger = zeroed_ledger();
    let price = 100_000_000_000_000u64;
    assert!(!logic::ledger_due(&ledger, Some(price)));

    // Six traders lose; each result writes the owner's balances.
    let mut traders: Vec<Trader> = (0..6u8)
        .map(|n| Trader { owner: Pubkey::new_from_array([n + 1; 32]), custody_generation: 7, ..trader(100 * USD, 50 * USD) })
        .collect();
    for (n, t) in traders.iter_mut().enumerate() {
        t.usdc_available -= (n as u64 + 1) * USD;
        assert!(logic::ledger_record(&mut ledger, t, (n as u64 + 1) * USD, 1_000 + n as i64));
    }
    assert_eq!((ledger.dirty_usd, ledger.dirty_since), (21 * USD, 1_000));
    // A second change of the same owner reuses its entry, with what it holds now.
    hold(&mut traders[0], 5, 0);
    traders[0].slots[0].collateral = USDPR;
    traders[0].usdc_queued = 3;
    assert!(logic::ledger_record(&mut ledger, &traders[0], 4 * USD, 1_010));
    assert_eq!(ledger.flags.iter().filter(|f| **f != 0).count(), 6);
    let entry = ledger.entries.iter().find(|e| e.owner == traders[0].owner).unwrap();
    assert_eq!(
        *entry,
        LedgerEntry {
            owner: traders[0].owner,
            generation: 7,
            usdc: traders[0].usdc_available,
            usdp_shares: 50 * USD,
            usdp_locked: traders[0].slots[0].margin,
            usdc_queued: 3,
        }
    );

    // Due only when the losses are worth SAVE_LOSS_LAMPORTS of SOL: $200 at $100 per SOL.
    assert!(!logic::ledger_due(&ledger, Some(price)), "$25 of losses, and no timer");
    assert!(logic::ledger_record(&mut ledger, &traders[5], 175 * USD, 1_020));
    assert!(logic::ledger_due(&ledger, Some(price)));
    assert!(!logic::ledger_due(&ledger, Some(price * 2)), "dearer SOL, higher threshold");
    assert!(!logic::ledger_due(&ledger, None), "no price, no save");

    // A save holds everything recorded, and carries the price for base.
    ledger.ops_usd = 9;
    logic::ledger_save(&mut ledger, 1_030, Some(price));
    assert_eq!((ledger.dirty_usd, ledger.dirty_since, ledger.saves, ledger.saved_at), (0, 0, 1, 1_030));
    assert_eq!((ledger.sol_price, ledger.ops_usd), (price, 0));
    assert!(ledger.flags.iter().all(|f| *f != 2) && !logic::ledger_due(&ledger, Some(1_000_000_000)));
    logic::ledger_save(&mut ledger, 1_040, None);
    assert_eq!((ledger.sol_price, ledger.saves), (0, 2));
}

#[test]
fn a_full_ledger_reuses_saved_entries_and_never_drops_unsaved_ones() {
    let mut ledger = zeroed_ledger();
    let trader = |n: usize| Trader { owner: Pubkey::new_from_array({ let mut k = [9u8; 32]; k[0] = n as u8; k[1] = (n >> 8) as u8; k }), layout: SETTLE_LAYOUT, ..Trader::default() };
    for n in 0..LEDGER_ENTRIES {
        assert!(logic::ledger_record(&mut ledger, &trader(n), 1, 1_000));
    }
    // Full of unsaved entries: a new owner's balances are not backed up until
    // a save (its loss still counts towards that save).
    assert!(!logic::ledger_record(&mut ledger, &trader(LEDGER_ENTRIES), 1, 1_001));
    assert_eq!(ledger.dirty_usd, LEDGER_ENTRIES as u64 + 1);
    logic::ledger_save(&mut ledger, 1_002, None);
    assert!(logic::ledger_record(&mut ledger, &trader(LEDGER_ENTRIES), 1, 1_004), "a saved entry is reused");
    assert_eq!(ledger.flags.iter().filter(|f| **f == 2).count(), 1);
    assert_eq!(ledger.flags.iter().filter(|f| **f == 1).count(), LEDGER_ENTRIES - 1);
}

#[test]
fn a_conversion_sends_the_sol_to_the_save_reserve_and_is_limited_by_the_reserve() {
    // $200 per SOL: 1 USD buys 5,000,000 lamports.
    let price = 200_000_000_000_000u64;
    let c = logic::conversion(2_000_000, u64::MAX, price).unwrap().unwrap();
    assert_eq!(c, logic::Conversion { usd: 2_000_000, operator: 0, reservoir: 10_000_000 });
    let c = logic::conversion(2_000_000, 2_500_000, price).unwrap().unwrap();
    assert_eq!((c.usd, c.operator + c.reservoir), (500_000, 2_500_000), "a short reserve converts what it can");
    assert_eq!(logic::conversion(CONVERT_DUST_USD - 1, u64::MAX, price).unwrap(), None);
    assert_eq!(logic::conversion(2_000_000, 0, price).unwrap(), None);
    assert_eq!(logic::conversion(2_000_000, u64::MAX, 0).unwrap(), None);
}

#[test]
fn the_ledger_keeps_its_size() {
    assert_eq!(8 + std::mem::size_of::<Ledger>(), 9_656);
    assert!(8 + std::mem::size_of::<Ledger>() <= MAX_ACCOUNT_GROWTH, "created in one instruction");
}
