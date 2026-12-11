//! Pure accounting and trading logic, free of account plumbing so it can be
//! unit tested on the host. Production math is reused from `acidpump-er`.
use crate::oracle;
use crate::state::*;
use crate::*;
use acidpump_er::{economics, math};

/// Reward index scale (same as the prototype).
pub const SCALE: u128 = 1_000_000_000_000;
/// lamports * PX-price / LAMPORT_USD_DIVISOR = USD atoms (6 decimals).
pub const LAMPORT_USD_DIVISOR: u128 = 1_000_000_000_000_000;

pub fn add(a: u64, b: u64) -> Result<u64> {
    a.checked_add(b).ok_or_else(|| error!(Fault::Arithmetic))
}

pub fn sub(a: u64, b: u64) -> Result<u64> {
    a.checked_sub(b).ok_or_else(|| error!(Fault::Funds))
}

pub fn lamports_to_usd(lamports: u64, sol_price: u64) -> Result<u64> {
    math::div(lamports as u128, sol_price as u128, LAMPORT_USD_DIVISOR)
}

// =====================================================================
// Triggers
// =====================================================================

/// Stop / take prices from basis points of the entry (prototype `thresholds`).
pub fn thresholds(entry: u64, bust: u64, long: bool, stop_bps: u16, take_bps: u16) -> Result<(u64, u64)> {
    require!(stop_bps <= 10_000 && take_bps <= 50_000, Fault::Trigger);
    let delta = |bps: u16| math::div(entry as u128, bps as u128, 10_000);

    let stop = if stop_bps == 0 {
        0
    } else {
        let d = delta(stop_bps)?;
        require!(d > 0, Fault::Trigger);
        let stop = if long { entry.checked_sub(d) } else { entry.checked_add(d) };
        stop.ok_or(Fault::Trigger)?
    };
    let take = if take_bps == 0 {
        0
    } else {
        let d = delta(take_bps)?;
        require!(d > 0, Fault::Trigger);
        let take = if long { entry.checked_add(d) } else { entry.checked_sub(d) };
        take.ok_or(Fault::Trigger)?
    };

    let stop_ok = stop_bps == 0 || if long { stop > bust && stop < entry } else { stop < bust && stop > entry };
    let take_ok = take_bps == 0 || if long { take > entry } else { take < entry && take > 0 };
    require!(stop_ok && take_ok, Fault::Trigger);
    Ok((stop, take))
}

/// 3 liquidation (any time), else after the hold: 1 stop, 2 take; 0 = none.
pub fn trigger_reason(slot: &Slot, price: u64, now: i64) -> u8 {
    if math::crossed(price, slot.bust, slot.long) {
        return REASON_LIQUIDATION;
    }
    if now - slot.opened_at < HOLD_SECONDS {
        return 0;
    }
    let stop_hit = slot.stop > 0 && if slot.long { price <= slot.stop } else { price >= slot.stop };
    if stop_hit {
        return REASON_STOP;
    }
    let take_hit = slot.take > 0 && if slot.long { price >= slot.take } else { price <= slot.take };
    if take_hit {
        return REASON_TAKE;
    }
    0
}

// =====================================================================
// ER: trader bookkeeping
// =====================================================================

pub fn open_count(trader: &Trader) -> usize {
    trader.slots.iter().filter(|s| s.state == SLOT_OPEN).count()
}

/// What this trader's next `commits` commits cost. MagicBlock charges no live
/// fee for the first `FREE_COMMITS` commits of a delegation, only the `apply`
/// action; after that `SETTLE_COST` each. `Trader.commits` counts every commit
/// of the account, so across a re-delegation it can only overstate the cost.
pub fn settle_cost(trader: &Trader, commits: u64) -> u64 {
    let free = FREE_COMMITS.saturating_sub(trader.commits).min(commits);
    (free * ACTION_FEE).saturating_add((commits - free).saturating_mul(SETTLE_COST))
}

/// Lamports a trader PDA needs for its next `settlements` commits: rent plus
/// what they cost.
pub fn settle_lamports_needed(trader: &Trader, rent: u64, settlements: u64) -> u64 {
    rent.saturating_add(settle_cost(trader, settlements))
}

// Fee budget. The trader PDA pays for its commits, and the only commits are
// the owner's own: a withdrawal, and closing the account. A position's result
// is final on the rollup (the pool takes it in the same instruction), so
// nothing is reserved for open positions or for a later cash-out. A commit
// needs its own cost when it is sent; when the balance is short the owner's
// wallet sends it first (MagicBlock's delegated-lamports transfer, a Solana
// transaction; the site does this as part of the withdrawal). Opening and
// restarting only need the account to stay rent-exempt after the crank's rent.

/// For the tick to send a withdrawal that is still waiting: that commit.
pub fn tick_settlements(_trader: &Trader) -> u64 {
    1
}

/// For a withdrawal: its own commit.
pub fn withdraw_settlements(_trader: &Trader) -> u64 {
    1
}

/// Lamports a trader PDA needs for `close_account`: rent, the commit that
/// undelegates it (with `apply`) and the `close_trader` action.
pub fn close_lamports_needed(trader: &Trader, rent: u64) -> u64 {
    settle_lamports_needed(trader, rent, 1).saturating_add(CLOSE_ACTION_FEE)
}

/// The crank may cancel itself only on a quiet tick: nothing closed or
/// committed in this transaction, no open slot, and no ledger save that is due
/// and still to be sent.
pub fn tick_may_cancel(closed: usize, committed: bool, uncommitted: bool, open_slots: usize) -> bool {
    closed == 0 && !committed && !uncommitted && open_slots == 0
}

/// The tick may ask MagicBlock to save the ledger only when it closed nothing
/// in this transaction. A close is final on the rollup and must never depend
/// on a delivery: a save request that failed would roll back every close made
/// in the same transaction, and the tick would fail the same way each time.
pub fn tick_may_save(closed: usize, due: bool, spaced: bool) -> bool {
    due && spaced && closed == 0
}

fn mix(hash: u64, value: u64) -> u64 {
    (hash ^ value).wrapping_mul(0x0000_0100_0000_01b3).rotate_left(23)
}

/// Brings a trader from before settle-at-cash-out onto this layout: clears
/// the bytes that held its ER claim list and marks it. The upgrade preflight
/// guarantees base had registered and paid every claim in that list, so
/// nothing is owed for them. Idempotent; every function that reads or writes
/// the fields calls it first.
pub fn adopt_layout(trader: &mut Trader) {
    if trader.layout == SETTLE_LAYOUT {
        return;
    }
    trader.usdp_won = 0;
    trader.commits = 0;
    trader.dirty_since = 0;
    trader.last_activity_ts = 0;
    trader.closing = 0;
    trader.watch_market = 0;
    trader.watch_price = 0;
    trader.watch_seen = 0;
    trader.slot_price = [0; MAX_SLOTS];
    trader.slot_changed = [0; MAX_SLOTS];
    trader.custody_generation = 0;
    trader.fee_prepaid = 0;
    trader.usdc_flipped = 0;
    trader.relayed_at = 0;
    trader.layout = SETTLE_LAYOUT;
}


/// True when `close_account` marked the trader for closing and nothing has
/// put it back to work since. Never set until the trader is on this layout
/// (the byte belonged to the old claim list).
pub fn closing(trader: &Trader) -> bool {
    trader.layout == SETTLE_LAYOUT && trader.closing == 1
}

/// Deterministic digest of everything `apply` acts on: what left the trading
/// account for the wallet. Results are final on the rollup and are not part
/// of it.
pub fn fingerprint(trader: &Trader) -> u64 {
    [trader.usdc_withdrawn, trader.usdp_withdrawn].iter().fold(0xcbf2_9ce4_8422_2325, |h, v| mix(h, *v))
}

/// True when the rollup holds results base has not been sent yet.
pub fn unsettled(trader: &Trader) -> bool {
    fingerprint(trader) != trader.committed_fingerprint
}

/// Starts the unsettled clock when a result first makes the trader differ from
/// its last commit.
fn mark_dirty(trader: &mut Trader, now: i64) {
    if trader.dirty_since == 0 && unsettled(trader) {
        trader.dirty_since = now.max(1);
    }
}

/// Records that the trader's current state is being committed.
pub fn mark_committed(trader: &mut Trader, now: i64) {
    adopt_layout(trader);
    trader.last_commit_ts = now;
    trader.committed_fingerprint = fingerprint(trader);
    trader.dirty_since = 0;
    trader.commits = trader.commits.saturating_add(1);
    // What a fee swap bought has now been spent.
    trader.fee_prepaid = 0;
}

// Couriers: the second road to Solana (`state::Courier`). The trader's own
// commit is the first road. When Solana has not applied a withdrawal some time
// after it was sent, a courier carries the same two cumulative counters in its
// own commit; base pays from whichever arrives first and the other one changes
// nothing. A trader whose own commits are no longer delivered withdraws by
// courier alone (`courier_withdraw`), which never touches the trader's commit.

/// True while Solana (the custody, as the rollup sees it) has not applied
/// everything this trader has withdrawn.
pub fn behind(trader: &Trader, custody: &Custody) -> bool {
    trader.usdc_withdrawn > custody.applied_usdc_withdrawn || trader.usdp_withdrawn > custody.applied_usdp_withdrawn
}

/// When a courier may carry the trader's withdrawals: Solana is behind, and
/// the last sending (the trader's own commit or an earlier courier) is at
/// least `RELAY_WAIT_SECONDS` old. A withdrawal that was never sent by either
/// road goes at once.
pub fn check_relay(trader: &Trader, custody: &Custody, now: i64) -> Result<()> {
    require!(behind(trader, custody), Fault::NothingToRelay);
    let sent = trader.last_commit_ts.max(trader.relayed_at);
    require!(unsettled(trader) || now.saturating_sub(sent) >= RELAY_WAIT_SECONDS, Fault::RelayEarly);
    Ok(())
}

/// What a courier's next commit costs: the action alone while its delegation
/// still has free commits, `SETTLE_COST` after.
pub fn courier_cost(sends: u64) -> u64 {
    if sends < FREE_COMMITS {
        ACTION_FEE
    } else {
        SETTLE_COST
    }
}

/// Loads the courier with the trader's counters, for the custody the rollup
/// sees, and with what one USDPR share is worth now (`usdp_index`, the
/// ledger's; 0 when the sender does not read the ledger). The message is a
/// copy of rollup state: nothing in it is chosen by the caller.
pub fn courier_load(courier: &mut Courier, trader: &Trader, custody: &Custody, now: i64, usdp_index: u64) {
    courier.owner = trader.owner;
    courier.generation = custody.legacy_last_claim_id;
    courier.usdc_credited = trader.usdc_credited;
    courier.usdp_credited = trader.usdp_credited;
    courier.usdc_withdrawn = trader.usdc_withdrawn;
    courier.usdp_withdrawn = trader.usdp_withdrawn;
    courier.usdp_index = usdp_index;
    courier.sent_at = now.max(1);
    courier.sends = courier.sends.saturating_add(1);
}

/// The multiplier the USDPR mint should show for `index`, when that is more
/// than the `shown` one: `index / SCALE`. None when there is nothing to do:
/// no index was carried (0), it is not an index (below `SCALE`, where the
/// index starts), or the mint already shows as much.
///
/// Only ever more: the index only rises, but what carries it to Solana (a
/// save, each courier) can arrive in any order, and a balance in a wallet
/// must never be shown going down.
pub fn raised_multiplier(index: u128, shown: f64) -> Option<f64> {
    if index < SCALE {
        return None;
    }
    let multiplier = index as f64 / SCALE as f64;
    (multiplier.is_finite() && multiplier > shown).then_some(multiplier)
}

/// Records that the trader's withdrawals are on their way to Solana by
/// courier: nothing is left unsent, and the trader's own commit count and
/// clock are untouched (that commit was not used).
pub fn mark_relayed(trader: &mut Trader, now: i64) {
    adopt_layout(trader);
    trader.committed_fingerprint = fingerprint(trader);
    trader.dirty_since = 0;
    trader.relayed_at = now.max(1);
    // What a fee swap bought has paid for this sending.
    trader.fee_prepaid = 0;
}

/// The snapshot base settles from a courier's message, if the message is for
/// this custody: same owner, same generation (a custody that was closed and
/// created again starts its counters at zero under a new tag, so a message
/// for the old one must never reach it).
pub fn courier_snapshot(courier: &Courier, custody: &Custody, usdc_mint: Pubkey) -> Option<TraderSnapshot> {
    let valid = courier.sent_at != 0
        && courier.owner == custody.owner
        && courier.generation == custody.legacy_last_claim_id;
    valid.then(|| courier.snapshot(usdc_mint))
}

/// The tick's settle rule (cash-outs commit on their own): unsettled results
/// are committed once the trader is flat and has been idle for
/// `SETTLE_IDLE_SECONDS`, or once the oldest one is `SETTLE_MAX_SECONDS` old.
/// A trader that is unsettled without a clock (left uncommitted by the
/// program before settle-at-cash-out) is due at once.
pub fn auto_settle_due(trader: &Trader, now: i64) -> bool {
    if !unsettled(trader) {
        return false;
    }
    let idle = open_count(trader) == 0 && now.saturating_sub(trader.last_activity_ts) >= SETTLE_IDLE_SECONDS;
    let stale = now.saturating_sub(trader.dirty_since) >= SETTLE_MAX_SECONDS;
    idle || stale
}

/// Credits new base deposits. Never credits more than deposited (counters are
/// cumulative). Winnings need no sync: the rollup balance already holds them.
/// A synced trader is back at work, so it is no longer marked for closing.
///
/// The program trades in USDPR only (owner's rule). A USDC deposit is credited
/// here and turned into USDPR by `pool_flip_deposits` in the same instruction;
/// on chain `sync_trader` is only called together with it
/// (`er::sync_and_flip`), and every instruction that credits deposits holds the
/// pool, so a USDC deposit never becomes a USDC balance.
///
/// A USDPR deposit adds to `usdp_available`, so the caller brings the dividend
/// record up to the pool's index first (`sync_and_flip` does all three).
pub fn sync_trader(trader: &mut Trader, custody: &Custody) {
    sync_without_deposits(trader, custody);
    if custody.usdp_deposited > trader.usdp_credited {
        trader.usdp_available += custody.usdp_deposited - trader.usdp_credited;
        trader.usdp_credited = custody.usdp_deposited;
    }
    if custody.usdc_deposited > trader.usdc_credited {
        trader.usdc_available += custody.usdc_deposited - trader.usdc_credited;
        trader.usdc_credited = custody.usdc_deposited;
    }
}

/// `sync_trader` without the deposits, for a tick that was not handed the
/// ledger (its crank template always carries it; this is the guard): they stay
/// uncredited until an instruction that holds the pool credits them, USDC as
/// USDPR and USDPR with the dividend record brought up first.
pub fn sync_without_deposits(trader: &mut Trader, custody: &Custody) {
    adopt_layout(trader);
    trader.closing = 0;
    trader.custody_generation = custody.legacy_last_claim_id;
}

/// What an instruction that holds the pool does to a trader before anything
/// else: the dividend record is brought up to the pool's index, new deposits
/// are credited, and deposited USDC becomes USDPR. Returns the USDC turned.
pub fn sync_and_flip(pool: &mut Ledger, trader: &mut Trader, custody: &Custody) -> Result<u64> {
    settle_dividends(trader, pool.usdp_index);
    sync_trader(trader, custody);
    pool_flip_deposits(pool, trader)
}

pub fn available_mut(trader: &mut Trader, collateral: u8) -> &mut u64 {
    if collateral == USDPR {
        &mut trader.usdp_available
    } else {
        &mut trader.usdc_available
    }
}

/// ER-side withdrawal: moves free collateral to the cumulative counter.
///
/// It lowers `usdp_available` without the pool at hand; every handler runs
/// `sync_and_flip` first in the same instruction, which leaves the dividend
/// record at the pool's index (`record_withdrawal_all`, `record_close`: the same).
pub fn record_withdrawal(trader: &mut Trader, collateral: u8, amount: u64) -> Result<()> {
    adopt_layout(trader);
    require!(collateral <= USDPR, Fault::Collateral);
    let available = available_mut(trader, collateral);
    // `u64::MAX`: everything in that currency (what a fee swap left of it).
    let amount = if amount == u64::MAX { *available } else { amount };
    require!(amount > 0, Fault::Amount);
    *available = sub(*available, amount)?;
    if collateral == USDPR {
        trader.usdp_withdrawn = add(trader.usdp_withdrawn, amount)?;
    } else {
        trader.usdc_withdrawn = add(trader.usdc_withdrawn, amount)?;
    }
    Ok(())
}

/// ER-side withdrawal of the whole free balance, both collaterals, so that one
/// settlement empties the account. Returns (USDC, lamports) withdrawn.
pub fn record_withdrawal_all(trader: &mut Trader) -> Result<(u64, u64)> {
    adopt_layout(trader);
    let (usdc, sol) = (trader.usdc_available, trader.usdp_available);
    require!(usdc > 0 || sol > 0, Fault::Amount);
    let usdc_withdrawn = add(trader.usdc_withdrawn, usdc)?;
    let usdp_withdrawn = add(trader.usdp_withdrawn, sol)?;
    (trader.usdc_available, trader.usdp_available) = (0, 0);
    (trader.usdc_withdrawn, trader.usdp_withdrawn) = (usdc_withdrawn, usdp_withdrawn);
    Ok((usdc, sol))
}

/// The minimum of a `withdraw`: the amount must be worth `MIN_WITHDRAW_USD`
/// (USDPR at `index`). `u64::MAX` (everything in that currency) is also let
/// through when a fee swap has just been paid for this withdrawal: it then
/// takes out what that swap left, which may be a little under the minimum.
pub fn check_min_withdrawal(trader: &Trader, collateral: u8, amount: u64, index: u64) -> Result<()> {
    require!(collateral <= USDPR, Fault::Collateral);
    let all = amount == u64::MAX;
    let amount = match (all, collateral == USDPR) {
        (true, true) => trader.usdp_available,
        (true, false) => trader.usdc_available,
        _ => amount,
    };
    let value = if collateral == USDPR { to_value(amount, index)? } else { amount };
    require!(value >= MIN_WITHDRAW_USD || (all && trader.fee_prepaid > 0), Fault::Amount);
    Ok(())
}

/// What `lamports` of SOL cost in a fee swap, in USD atoms: their worth at
/// `sol_price` plus the margin (`FEE_SWAP_PERCENT`), rounded up, at least one
/// atom.
pub fn fee_swap_price(lamports: u64, sol_price: u64) -> Result<u64> {
    let worth = lamports as u128 * sol_price as u128 * FEE_SWAP_PERCENT as u128;
    Ok(math::ceil(worth, LAMPORT_USD_DIVISOR * 100)?.max(1))
}

/// The trader's side of a fee swap: `usd` worth of USDC or USDPR leaves their
/// balance for the SOL-costs bucket (5), which the next save sells for SOL.
/// USDC is the trader's own; for USDPR, shares worth it are burned and the USDC
/// behind them leaves the pool. Returns what was paid (USDC atoms or shares),
/// or None, changing nothing, when the balance (or the pool) does not hold it.
pub fn pool_fee_swap(pool: &mut Ledger, trader: &mut Trader, collateral: u8, usd: u64) -> Result<Option<u64>> {
    require!(collateral <= USDPR, Fault::Collateral);
    let paid = if collateral == USDPR {
        let shares = to_shares_up(usd, pool.usdp_index)?;
        if trader.usdp_available < shares || pool.pool_usdc < usd {
            return Ok(None);
        }
        settle_dividends(trader, pool.usdp_index);
        trader.usdp_available -= shares;
        pool.usdp_shares = sub(pool.usdp_shares, shares)?;
        pool.pool_usdc -= usd;
        shares
    } else {
        if trader.usdc_available < usd {
            return Ok(None);
        }
        trader.usdc_available -= usd;
        usd
    };
    pool.costs_usdc = add(pool.costs_usdc, usd)?;
    Ok(Some(paid))
}

/// What `sell_sol` pays for SOL, in percent of the feed price, when the
/// Reserve holds `spare` lamports above the ledger's rent.
pub fn sol_buy_percent(spare: u64) -> u64 {
    let short = SOL_TARGET_LAMPORTS.saturating_sub(spare) as u128;
    SOL_BUY_MIN_PERCENT + ((SOL_BUY_MAX_PERCENT - SOL_BUY_MIN_PERCENT) as u128 * short / SOL_TARGET_LAMPORTS as u128) as u64
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SolPurchase {
    /// Lamports taken from the seller.
    pub lamports: u64,
    /// USDC paid for them.
    pub usd: u64,
    /// Percent of the feed price paid.
    pub percent: u64,
}

/// The Reserve buys SOL: `offered` lamports from the trader, paid in USDC out
/// of `costs_usdc` into the trader's USDC balance (from where it is withdrawn
/// like any USDC). It takes no more than brings its SOL (`spare` above the
/// ledger's rent) up to the target, and no more than the costs can pay for at
/// `sol_buy_percent` of `sol_price`. The payment is rounded down and the SOL
/// for a part payment up, so the Reserve never pays more than its price.
/// Fails when what is left to trade is under `SOL_SELL_MIN_LAMPORTS`.
pub fn pool_buy_sol(pool: &mut Ledger, trader: &mut Trader, offered: u64, spare: u64, sol_price: u64) -> Result<SolPurchase> {
    require!(sol_price > 0, Fault::Oracle);
    let percent = sol_buy_percent(spare);
    let mut lamports = offered.min(SOL_TARGET_LAMPORTS.saturating_sub(spare));
    let pays = |lamports: u64| -> Result<u64> {
        u64::try_from(lamports_to_usd(lamports, sol_price)? as u128 * percent as u128 / 100).map_err(|_| error!(Fault::Arithmetic))
    };
    let mut usd = pays(lamports)?;
    if usd > pool.costs_usdc {
        // The costs pay for less: only the SOL they pay for is taken.
        usd = pool.costs_usdc;
        let needed = math::ceil(usd as u128 * 100 * LAMPORT_USD_DIVISOR, sol_price as u128 * percent as u128)?;
        lamports = lamports.min(needed);
        usd = usd.min(pays(lamports)?);
    }
    require!(lamports >= SOL_SELL_MIN_LAMPORTS && usd > 0, Fault::Amount);
    pool.costs_usdc -= usd;
    pool.sol_bought = pool.sol_bought.saturating_add(lamports);
    trader.usdc_available = add(trader.usdc_available, usd)?;
    Ok(SolPurchase { lamports, usd, percent })
}

/// ER-side close of a flat trader: cashes out the whole free balance like
/// `record_withdrawal_all` (an empty balance is fine) and marks the trader so
/// that anyone may close it on base once it is undelegated and settled.
/// Returns (USDC, lamports) withdrawn.
pub fn record_close(trader: &mut Trader) -> Result<(u64, u64)> {
    adopt_layout(trader);
    require!(open_count(trader) == 0, Fault::Positions);
    // A closed trader could not be paid by the redemption queue.
    require!(trader.usdc_queued == 0, Fault::Balance);
    let cashed_out = if trader.usdc_available > 0 || trader.usdp_available > 0 {
        record_withdrawal_all(trader)?
    } else {
        (0, 0)
    };
    trader.closing = 1;
    Ok(cashed_out)
}

#[derive(Clone, Copy, Debug, Default)]
pub struct OpenRequest {
    pub market: u8,
    pub long: bool,
    pub leverage: u16,
    pub collateral: u8,
    pub margin: u64,
    pub stop_bps: u16,
    pub take_bps: u16,
    pub limit_price: u64,
}

/// Risk limits read from the Config clone.
#[derive(Clone, Copy, Debug, Default)]
pub struct Limits {
    pub paused: bool,
    pub min_entry_usd: u64,
    pub max_leverage: u16,
}

impl From<&Config> for Limits {
    fn from(c: &Config) -> Self {
        Limits {
            paused: c.paused,
            min_entry_usd: c.min_entry_usd,
            max_leverage: c.max_leverage,
        }
    }
}

/// The largest leveraged total (margin times leverage) one position may have
/// right now: `POOL_POSITION_MULTIPLE` times the pool's USDC. It moves with
/// the pool: deposits and lost bets raise it, redemptions lower it. An empty
/// pool takes no bets.
pub fn position_cap(pool: &Ledger) -> u64 {
    pool.pool_usdc.saturating_mul(POOL_POSITION_MULTIPLE)
}

fn side_oi(market: &mut Market, long: bool) -> &mut u64 {
    if long {
        &mut market.oi_long
    } else {
        &mut market.oi_short
    }
}

// =====================================================================
// Market registry, precision and leverage
// =====================================================================

/// `min(Config.max_leverage, market.max_leverage if nonzero)`.
pub fn effective_max_leverage(config_max: u16, market_max: u16) -> u16 {
    if market_max == 0 {
        config_max
    } else {
        config_max.min(market_max)
    }
}

/// Precision rule: `raw >= MIN_TICKS_PER_BUST * leverage`.
pub fn check_precision(raw: u64, leverage: u16) -> Result<()> {
    require!(raw >= MIN_TICKS_PER_BUST.saturating_mul(leverage as u64), Fault::Precision);
    Ok(())
}

/// Highest leverage the precision rule allows at `raw` (0 = not tradable).
pub fn precision_leverage_cap(raw: u64) -> u64 {
    raw / MIN_TICKS_PER_BUST
}

/// An entry a new position may use: listed, below `count`, with OPEN set.
pub fn tradable_market(markets: &Markets, index: u8) -> Result<Market> {
    let market = markets.listed(index).ok_or(Fault::Market)?;
    require!(market.open(), Fault::Market);
    Ok(*market)
}

/// An entry an exit may use: listed, whether or not OPEN is set.
pub fn listed_market(markets: &Markets, index: u8) -> Result<Market> {
    markets.listed(index).copied().ok_or_else(|| error!(Fault::Market))
}

/// Appends a market with `LISTED | OPEN` (`add_markets` rules; the caller has
/// already checked that `feed` is the canonical PDA of `new.lazer_id` and
/// decoded it fresh to `raw`). Returns the new index.
pub fn add_market(markets: &mut Markets, new: &NewMarket, feed: Pubkey, raw: u64) -> Result<u8> {
    let count = markets.count as usize;
    require!(count < MAX_MARKETS, Fault::Market);
    require!(new.exponent <= MAX_EXPONENT, Fault::Params);
    require!(new.max_leverage <= MAX_LEVERAGE, Fault::Params);
    require!(raw >= MIN_TICKS_PER_BUST, Fault::Precision);
    require!(markets.entries[..count].iter().all(|m| m.lazer_id != new.lazer_id), Fault::Market);
    // Indices 0..3 are the launch markets in order, so SOL_MARKET stays SOL.
    if let Some(&launch) = LAUNCH_LAZER_IDS.get(count) {
        require!(new.lazer_id == launch, Fault::Market);
    }
    markets.entries[count] = Market {
        feed,
        oi_long: 0,
        oi_short: 0,
        oi_cap: new.oi_cap,
        lazer_id: new.lazer_id,
        max_leverage: new.max_leverage,
        exponent: new.exponent,
        flags: MARKET_LISTED | MARKET_OPEN,
    };
    markets.count += 1;
    Ok(count as u8)
}

/// `set_market` rules: a listed index, known flag bits, LISTED kept, and VOID
/// only on a market frozen to new entries (OPEN clear).
pub fn set_market(markets: &mut Markets, index: u8, flags: u8, max_leverage: u16, oi_cap: u64) -> Result<()> {
    require!((index as u16) < markets.count, Fault::Market);
    let known = MARKET_LISTED | MARKET_OPEN | MARKET_VOID | MARKET_SESSION;
    require!(flags & MARKET_LISTED != 0 && flags & !known == 0, Fault::Params);
    require!(flags & MARKET_VOID == 0 || flags & MARKET_OPEN == 0, Fault::Params);
    require!(max_leverage <= MAX_LEVERAGE, Fault::Params);
    let market = &mut markets.entries[index as usize];
    // SESSION describes the feed, not a setting: once set it stays, whatever
    // flags a later call passes.
    market.flags = flags | (market.flags & MARKET_SESSION);
    market.max_leverage = max_leverage;
    market.oi_cap = oi_cap;
    Ok(())
}

/// True when `market` is a SESSION market (its feed stops while it is closed).
pub fn session(markets: &Markets, market: u8) -> bool {
    (market as u16) < markets.count && markets.entries[market as usize].flags & MARKET_SESSION != 0
}

/// `watch`: remembers the price the owner saw in `market` and when.
pub fn record_watch(trader: &mut Trader, market: u8, price: u64, now: i64) {
    trader.watch_market = market as u64 + 1;
    trader.watch_price = price;
    trader.watch_seen = now;
}

/// An open in a SESSION market must show that the market is trading: the owner
/// watched this market within `LIVE_SECONDS` and the price has changed since.
/// While the market is closed the price never changes, so nothing opens at the
/// stale price; when it reopens, the first open is at the new price.
pub fn check_live(trader: &Trader, market: u8, price: u64, now: i64) -> Result<()> {
    let watched = trader.layout == SETTLE_LAYOUT
        && trader.watch_market == market as u64 + 1
        && now >= trader.watch_seen
        && now - trader.watch_seen <= LIVE_SECONDS;
    require!(watched && price != trader.watch_price, Fault::Stopped);
    Ok(())
}

/// Tick, for an open slot in a SESSION market: notes a changed price, and
/// returns true once the price has not changed for `STOP_SECONDS`.
pub fn slot_stopped(trader: &mut Trader, index: usize, price: u64, now: i64) -> bool {
    if trader.slot_price[index] != price {
        trader.slot_price[index] = price;
        trader.slot_changed[index] = now;
        return false;
    }
    now - trader.slot_changed[index] > STOP_SECONDS
}

/// True when a SESSION slot has had no fresh price since its price last
/// changed, for longer than `STOP_SECONDS` (the feed went silent).
pub fn slot_silent(trader: &Trader, index: usize, now: i64) -> bool {
    trader.slot_price[index] != 0 && now - trader.slot_changed[index] > STOP_SECONDS
}

/// True when `market` is listed and voided: its exits settle at entry.
pub fn voided(markets: &Markets, market: u8) -> bool {
    markets.listed(market).is_some_and(|m| m.void())
}

// =====================================================================
// Crank coverage
// =====================================================================

/// True when an open slot holds `market`.
pub fn holds_market(trader: &Trader, market: u8) -> bool {
    trader.slots.iter().any(|s| s.state == SLOT_OPEN && s.market == market)
}

/// True when the trader's latest crank was built by this version
/// (`CRANK_TEMPLATE_V2`), not by the four-market program before the upgrade.
pub fn crank_template_current(trader: &Trader) -> bool {
    trader.crank_generation & CRANK_TEMPLATE_V2 != 0
}

/// `crank_generation` after a crank is created: the next seed, marked current.
pub fn next_crank_generation(generation: u32) -> u32 {
    generation.wrapping_add(1) | CRANK_TEMPLATE_V2
}

/// Decided before an open into `market` fills its slot: the open must create
/// a crank (none active) or replace it (the active one was built before the
/// upgrade and fails every tick, or it cannot cover `market` because no other
/// open slot holds it). Invariant: the active crank's template includes the
/// feed of every market with an open slot.
pub fn crank_change_needed(trader: &Trader, market: u8) -> bool {
    !trader.crank_active || !crank_template_current(trader) || !holds_market(trader, market)
}

/// The feeds a tick template must carry after the fixed accounts: those of
/// the distinct listed markets of all open slots, in slot order, without the
/// SOL feed (already fixed in the template).
pub fn covered_feeds(trader: &Trader, markets: &Markets) -> Vec<Pubkey> {
    let mut feeds: Vec<Pubkey> = Vec::with_capacity(MAX_SLOTS);
    for slot in trader.slots.iter().filter(|s| s.state == SLOT_OPEN) {
        let Some(market) = markets.listed(slot.market) else { continue };
        if market.feed != SOL_FEED && !feeds.contains(&market.feed) {
            feeds.push(market.feed);
        }
    }
    feeds
}

/// Validates and fills a slot in a tradable registry market. Returns the slot index.
pub fn open_position(
    trader: &mut Trader,
    markets: &mut Markets,
    limits: &Limits,
    req: &OpenRequest,
    quote: oracle::Quote,
    pool: &mut Ledger,
    now: i64,
) -> Result<usize> {
    adopt_layout(trader);
    require!(!limits.paused, Fault::Paused);
    let entry = tradable_market(markets, req.market)?;
    let price = quote.price;
    // A position is opened with USDC or with USDPR and holds a USD value. A
    // USDC margin stays the trader's until the close; USDPR shares worth the
    // margin are retired while the position is open.
    require!(req.collateral <= USDPR, Fault::Collateral);
    if entry.flags & MARKET_SESSION != 0 {
        check_live(trader, req.market, price, now)?;
    }
    require!(req.margin > 0, Fault::Amount);
    if req.limit_price > 0 {
        let within = if req.long { price <= req.limit_price } else { price >= req.limit_price };
        require!(within, Fault::Slippage);
    }

    let margin_usd = req.margin;
    require!(margin_usd >= limits.min_entry_usd, Fault::Amount);
    let max_leverage = effective_max_leverage(limits.max_leverage, entry.max_leverage);
    require!(req.leverage >= 1 && req.leverage <= max_leverage, Fault::Leverage);
    check_precision(quote.raw, req.leverage)?;
    // USDPR is held as shares: the margin takes the shares that cover it.
    let taken = if req.collateral == USDPR { to_shares_up(req.margin, pool.usdp_index)? } else { req.margin };
    require!(*available_mut(trader, req.collateral) >= taken, Fault::Funds);
    let index = trader.slots.iter().position(|s| s.state == SLOT_FREE).ok_or(Fault::NoSlot)?;

    let market = &mut markets.entries[req.market as usize];
    let notional = margin_usd.checked_mul(req.leverage as u64).ok_or(Fault::Arithmetic)?;
    // The bet scales with the pool: there is no fixed maximum, only this.
    require!(notional <= position_cap(pool), Fault::PoolLimit);
    let cap = market.oi_cap;
    let new_oi = add(*side_oi(market, req.long), notional)?;
    require!(cap == 0 || new_oi <= cap, Fault::OpenInterest);

    let bust = math::bust(price, req.leverage, req.long)?;
    let (stop, take) = thresholds(price, bust, req.long, req.stop_bps, req.take_bps)?;

    // All checks passed; mutate.
    settle_dividends(trader, pool.usdp_index);
    *available_mut(trader, req.collateral) -= taken;
    if req.collateral == USDPR {
        // Retired while the position holds their value.
        pool.usdp_shares = pool.usdp_shares.saturating_sub(taken);
        pool.usdp_locked = pool.usdp_locked.saturating_add(req.margin);
    }
    *side_oi(market, req.long) = new_oi;
    trader.nonce = add(trader.nonce, 1)?;
    trader.last_activity_ts = now;
    trader.closing = 0;
    trader.slot_price[index] = price;
    trader.slot_changed[index] = now;
    trader.slots[index] = Slot {
        state: SLOT_OPEN,
        market: req.market,
        long: req.long,
        collateral: req.collateral,
        leverage: req.leverage,
        margin: req.margin,
        entry_usd: margin_usd,
        entry: price,
        bust,
        stop,
        take,
        opened_at: now,
        nonce: trader.nonce,
    };
    Ok(index)
}

/// Recomputes stop / take for an open slot.
pub fn set_slot_triggers(trader: &mut Trader, index: usize, stop_bps: u16, take_bps: u16) -> Result<()> {
    let slot = trader.slots.get_mut(index).ok_or(Fault::State)?;
    require!(slot.state == SLOT_OPEN, Fault::State);
    let (stop, take) = thresholds(slot.entry, slot.bust, slot.long, stop_bps, take_bps)?;
    slot.stop = stop;
    slot.take = take;
    Ok(())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Closed {
    pub record: TradeRecord,
    /// The profit (0 for a loss).
    pub profit: u64,
    /// USDPR shares the close paid.
    pub shares: u64,
    /// Lazer id of the slot's registry entry.
    pub lazer_id: u32,
}

enum Outcome {
    Loss { loss: u64 },
    Win { profit: u64 },
}

fn outcome(slot: &Slot, price: u64, reason: u8) -> Result<Outcome> {
    // A voided market settles at entry: nothing lost, nothing won.
    if reason == REASON_VOID {
        return Ok(Outcome::Loss { loss: 0 });
    }
    let (win, amount) = if reason == REASON_LIQUIDATION {
        (false, slot.margin)
    } else {
        math::pnl(slot.margin, slot.entry, price, slot.leverage, slot.long)?
    };
    if !win {
        return Ok(Outcome::Loss { loss: amount });
    }
    let profit = economics::winning_profit(slot.margin, slot.entry, price, slot.leverage, false)?.net;
    Ok(Outcome::Win { profit })
}

/// Closes a slot at `price`.
/// Exits are never blocked by caps, pause or delisting. Open interest comes off
/// the slot's registry entry. Every close pays in USDPR, whatever the result
/// and whatever the position was opened with: what is left of the margin
/// after a loss, or the margin plus the profit, is minted to the trader at the
/// pool's current index. The pool takes the result in the same step
/// (`pool_close`): a USDC margin joins it, a loss is split and its rewards
/// part raises the index. `REASON_VOID` (only for a voided market) returns the
/// margin with zero P&L whatever `price` is.
#[allow(clippy::too_many_arguments)]
pub fn finalize(
    trader: &mut Trader,
    book: &mut Book,
    markets: &mut Markets,
    index: usize,
    price: u64,
    reason: u8,
    pool: &mut Ledger,
    now: i64,
) -> Result<Closed> {
    adopt_layout(trader);
    let slot = *trader.slots.get(index).ok_or(Fault::State)?;
    require!(slot.state == SLOT_OPEN, Fault::State);
    require!(reason != REASON_VOID || voided(markets, slot.market), Fault::Market);
    let (loss, profit) = match outcome(&slot, price, reason)? {
        Outcome::Loss { loss } => (loss, 0),
        Outcome::Win { profit } => (0, profit),
    };

    let notional = slot.entry_usd.saturating_mul(slot.leverage as u64);
    let market = &mut markets.entries[slot.market as usize];
    let oi = side_oi(market, slot.long);
    *oi = oi.saturating_sub(notional);
    let mut closed = Closed { lazer_id: market.lazer_id, profit, ..Closed::default() };

    closed.shares = pool_close(pool, trader, &slot, loss, profit)?;
    let pnl_usd: i64 =
        if loss > 0 { -(loss.min(i64::MAX as u64) as i64) } else { profit.min(i64::MAX as u64) as i64 };
    if profit > 0 {
        trader.wins += 1;
    }
    trader.trades += 1;
    trader.realized_pnl_usd = trader.realized_pnl_usd.saturating_add(pnl_usd);
    trader.slots[index] = Slot::default();
    trader.last_activity_ts = now;
    mark_dirty(trader, now);

    closed.record = TradeRecord {
        owner: trader.owner,
        market: slot.market,
        long: slot.long as u8,
        collateral: slot.collateral,
        leverage: slot.leverage,
        margin_usd: slot.entry_usd,
        pnl_usd,
        reason,
        closed_at: now,
        _pad: [0; 2],
    };
    push_recent(book, closed.record);
    update_leaders(&mut book.leaders, trader.owner, trader.realized_pnl_usd, trader.trades);
    Ok(closed)
}

/// Total leveraged volume: an opened position adds its notional (the bet times
/// the leverage, USD atoms) to the Book. A count for display: it saturates
/// and can never stop an open.
pub fn count_volume(book: &mut Book, margin_usd: u64, leverage: u16) {
    book.total_volume = book.total_volume.saturating_add(margin_usd.saturating_mul(leverage as u64));
}

pub fn push_recent(book: &mut Book, record: TradeRecord) {
    let head = book.recent_head as usize % RECENT;
    book.recent[head] = record;
    book.recent_head = ((head + 1) % RECENT) as u32;
    book.total_trades += 1;
}

/// Insert / replace by realized PnL, sorted descending, one entry per owner.
pub fn update_leaders(leaders: &mut [Leader; LEADERS], owner: Pubkey, realized_pnl_usd: i64, trades: u32) {
    if let Some(existing) = leaders.iter().position(|l| l.owner == owner) {
        leaders.copy_within(existing + 1.., existing);
        leaders[LEADERS - 1] = Leader::default();
    }
    let occupied = leaders.iter().take_while(|l| l.owner != Pubkey::default()).count();
    let position = leaders[..occupied]
        .iter()
        .position(|l| realized_pnl_usd > l.realized_pnl_usd)
        .unwrap_or(occupied);
    if position >= LEADERS {
        return;
    }
    leaders.copy_within(position..LEADERS - 1, position + 1);
    leaders[position] = Leader { owner, realized_pnl_usd, trades, _pad: [0; 4] };
}

/// Hydra crank seed: sha256("paperacid-crank" || trader || generation_le).
pub fn crank_seed(trader: &Pubkey, generation: u32) -> [u8; 32] {
    solana_sha256_hasher::hashv(&[b"paperacid-crank", trader.as_ref(), &generation.to_le_bytes()]).to_bytes()
}

// =====================================================================
// Base: production split, AMM fixture, staking rewards
// =====================================================================

// =====================================================================
// The pool (rollup)
// =====================================================================
//
// The pool's books live in the shared ledger, on the rollup, next to the
// trades: its USDC, every USDPR share, the index, the split buckets and the
// redemption queue. A result and everything it does to the pool happen in one
// instruction, so nobody can act on a result before the pool has it. Solana
// holds the real USDC and the real USDPR token and moves them only when a
// trader deposits or withdraws.
//
// USDPR exists as shares. One share is worth `usdp_index / SCALE` USDC, and
// below a "value" is USD atoms.
//
//   - provide: USDC from the trading balance joins the pool, the same value
//     of USDPR is minted;
//   - a position holds a USD value. Opened with USDPR, shares worth the margin
//     are retired while it is open; opened with USDC, the USDC stays the
//     trader's until the close;
//   - every close pays in USDPR: what is left of the margin after a loss, or
//     margin plus profit. A USDC margin joins the pool in the same step;
//   - a loss goes through the production split: the pool keeps its part, the
//     buckets take theirs, and the rewards part raises the index at once, so
//     every USDPR is worth more wherever it is held;
//   - redeem: USDPR is burned and its value is owed in USDC, first in, first
//     out, paid as the pool has it. `debt` is everything still owed.
//
// Nothing guarantees the pool holds a USDC for every USDPR: a profit is paid in
// new USDPR. That is when the queue forms.

/// USDC worth of `shares` at `index`, rounded down.
pub fn to_value(shares: u64, index: u64) -> Result<u64> {
    u64::try_from(shares as u128 * index as u128 / SCALE).map_err(|_| error!(Fault::Arithmetic))
}

/// Shares worth `value` at `index`, rounded down.
pub fn to_shares(value: u64, index: u64) -> Result<u64> {
    require!(index > 0, Fault::State);
    u64::try_from(value as u128 * SCALE / index as u128).map_err(|_| error!(Fault::Arithmetic))
}

/// Shares that cover `value`, rounded up.
pub fn to_shares_up(value: u64, index: u64) -> Result<u64> {
    require!(index > 0, Fault::State);
    u64::try_from((value as u128 * SCALE).div_ceil(index as u128)).map_err(|_| error!(Fault::Arithmetic))
}

/// What `shares` of USDPR are paid when the index rises from `from` to `to`:
/// `pool_reward` raises it by the dividend per share. Rounded down.
pub fn dividend(shares: u64, from: u64, to: u64) -> u64 {
    if to <= from {
        return 0;
    }
    u64::try_from(shares as u128 * (to - from) as u128 / SCALE).unwrap_or(u64::MAX)
}

/// Brings a trader's dividend record up to the pool's `index`: adds what its
/// USDPR has been paid since the record was last brought up. A dividend moves
/// nothing in the trader (the index rises and every share is worth more), so
/// this is called before every change of `usdp_available`: each rise of the
/// index is then counted on exactly the shares that were held through it.
/// Between calls the rest is `dividend(usdp_available, dividend_index, index)`,
/// which any reader can add.
///
/// The index starts at `SCALE` and only rises, so a `dividend_index` outside
/// `SCALE..=index` is not a record: a new account (0), an account from before
/// the record existed (the bytes of the fields it replaced), or an earlier
/// ledger. The record then starts here, at nothing.
///
/// It cannot fail: counting must never stand in the way of a close or a
/// withdrawal.
pub fn settle_dividends(trader: &mut Trader, index: u64) {
    let seen = trader.dividend_index;
    if seen < SCALE as u64 || seen > index {
        trader.dividends = 0;
    } else {
        trader.dividends = trader.dividends.saturating_add(dividend(trader.usdp_available, seen, index));
    }
    trader.dividend_index = index;
}

/// Mints USDPR worth `value` to the trader. Returns the shares.
fn pool_mint(pool: &mut Ledger, trader: &mut Trader, value: u64) -> Result<u64> {
    let shares = to_shares(value, pool.usdp_index)?;
    let held = add(trader.usdp_available, shares)?;
    // A losing close has raised the index a few lines before this: what the
    // trader already held is paid for it; what is minted now is not.
    settle_dividends(trader, pool.usdp_index);
    trader.usdp_available = held;
    pool.usdp_shares = add(pool.usdp_shares, shares)?;
    Ok(shares)
}

/// A reward joins the pool and raises the index: every USDPR is worth that
/// much more. With nobody holding USDPR it simply stays in the pool.
fn pool_reward(pool: &mut Ledger, amount: u64) -> Result<()> {
    pool.pool_usdc = add(pool.pool_usdc, amount)?;
    if amount == 0 || pool.usdp_shares == 0 {
        return Ok(());
    }
    let delta = u64::try_from(amount as u128 * SCALE / pool.usdp_shares as u128).map_err(|_| error!(Fault::Arithmetic))?;
    if delta > 0 {
        pool.usdp_index = add(pool.usdp_index, delta)?;
        pool.total_rewards = add(pool.total_rewards, amount)?;
    }
    Ok(())
}

/// The pool's USDC as basis points of the USDPR in circulation (its worth in
/// USDC: every share at the index, plus the value in positions opened with
/// USDPR). Zero while redemptions are queued: the pool is short then, whatever
/// it holds. With no USDPR at all, a pool that holds anything covers it fully.
pub fn pool_cover(pool: &Ledger) -> Result<u64> {
    if pool.debt > 0 {
        return Ok(0);
    }
    let circulating = add(to_value(pool.usdp_shares, pool.usdp_index)?, pool.usdp_locked)?;
    if circulating == 0 {
        return Ok(if pool.pool_usdc == 0 { 0 } else { u64::MAX });
    }
    Ok(u64::try_from(pool.pool_usdc as u128 * 10_000 / circulating as u128).unwrap_or(u64::MAX))
}

/// How a loss is shared, by how well the pool covers USDPR (owner's rule,
/// 2026-12-04). `cover` is `pool_cover`. Returns (dividends, owner amount) in
/// basis points of the loss; the rest grows the pool.
///
/// - Dividends, paid to USDPR holders at once, are the cover above 100%, point
///   for point: none at 100% or under, 3% at 103%, at most 50% from 150%.
/// - The owner amount is 1% up to 110% cover and rises evenly to 5% at 150%.
///   `COSTS_PERCENT` of it becomes SOL for the platform's costs; the rest is
///   paid to the owner in USDPR.
pub fn loss_shares(cover: u64) -> (u64, u64) {
    let dividends = cover.saturating_sub(10_000).min(5_000);
    let owner = 100 + cover.saturating_sub(11_000).min(4_000) / 10;
    (dividends, owner)
}

/// Splits `received` loss USDC that has left the pool, at the `cover` the pool
/// had before the close. The costs part of the owner amount goes to bucket 5
/// (cumulative, brought to Solana and sold for SOL by the next save). All the
/// rest returns to the pool: the dividends raise the index, the owner's part
/// is paid in USDPR minted to `owner_shares` (priced after the dividends, so
/// it earns nothing from this loss), and what remains, with all rounding,
/// grows the pool.
pub fn pool_allocate(pool: &mut Ledger, received: u64, cover: u64) -> Result<()> {
    if received == 0 {
        return Ok(());
    }
    let (dividends_bps, owner_bps) = loss_shares(cover);
    let part = |bps: u64| (received as u128 * bps as u128 / 10_000) as u64;
    let (dividends, fee) = (part(dividends_bps), part(owner_bps));
    let costs = fee * COSTS_PERCENT / 100;
    pool.costs_usdc = add(pool.costs_usdc, costs)?;
    pool.pool_usdc = add(pool.pool_usdc, received - dividends - costs)?;
    pool_reward(pool, dividends)?;
    let shares = to_shares(fee - costs, pool.usdp_index)?;
    pool.usdp_shares = add(pool.usdp_shares, shares)?;
    pool.owner_shares = add(pool.owner_shares, shares)?;
    Ok(())
}

/// Moves `shares` of the owner's USDPR from the pool's books to a trading
/// account.
pub fn pool_claim_owner(pool: &mut Ledger, trader: &mut Trader, shares: u64) -> Result<()> {
    require!(shares > 0, Fault::Amount);
    require!(shares <= pool.owner_shares, Fault::Funds);
    let held = add(trader.usdp_available, shares)?;
    pool.owner_shares -= shares;
    settle_dividends(trader, pool.usdp_index);
    trader.usdp_available = held;
    Ok(())
}

/// What a close does to the pool and to the trader's balances. `loss` and
/// `profit` are the result (at most one is non-zero). Returns the USDPR shares
/// paid.
fn pool_close(pool: &mut Ledger, trader: &mut Trader, slot: &Slot, loss: u64, profit: u64) -> Result<u64> {
    // The split of a loss follows the pool as it stood before this close.
    let cover = pool_cover(pool)?;
    if slot.collateral == USDPR {
        pool.usdp_locked = sub(pool.usdp_locked, slot.margin)?;
    } else {
        // The USDC margin joins the pool now, with the USDPR the close pays.
        pool.pool_usdc = add(pool.pool_usdc, slot.margin)?;
        trader.usdc_swapped = add(trader.usdc_swapped, slot.margin)?;
    }
    if loss > 0 {
        // The lost value never becomes USDPR; the USDC behind it is split, as
        // far as the pool holds it, before the payout is priced, so a loser
        // earns nothing from their own loss.
        let backed = loss.min(pool.pool_usdc);
        pool.pool_usdc -= backed;
        pool_allocate(pool, backed, cover)?;
        trader.usdp_lost = add(trader.usdp_lost, loss)?;
    }
    trader.usdp_won = add(trader.usdp_won, profit)?;
    pool_mint(pool, trader, add(slot.margin - loss, profit)?)
}

/// USDC from the trading balance joins the pool; the same value of USDPR is
/// minted. Returns the shares.
pub fn pool_provide(pool: &mut Ledger, trader: &mut Trader, amount: u64) -> Result<u64> {
    require!(amount > 0, Fault::Amount);
    let shares = to_shares(amount, pool.usdp_index)?;
    require!(shares > 0, Fault::Amount);
    trader.usdc_available = sub(trader.usdc_available, amount)?;
    trader.usdc_provided = add(trader.usdc_provided, amount)?;
    pool.pool_usdc = add(pool.pool_usdc, amount)?;
    pool_mint(pool, trader, amount)
}

/// Owner's rule: a trader holds one balance, USDPR. USDC they bring in becomes
/// USDPR at the pool's value as soon as an instruction that holds the pool
/// touches them. This turns the deposits not turned yet, as far as that USDC
/// is still in the balance, and marks every deposit so far as handled, so
/// USDC that arrives later from a redemption (on its way to the wallet) is
/// left alone. Returns the USDC turned.
pub fn pool_flip_deposits(pool: &mut Ledger, trader: &mut Trader) -> Result<u64> {
    if trader.usdc_credited <= trader.usdc_flipped {
        return Ok(0);
    }
    let amount = (trader.usdc_credited - trader.usdc_flipped).min(trader.usdc_available);
    trader.usdc_flipped = trader.usdc_credited;
    if amount == 0 || to_shares(amount, pool.usdp_index)? == 0 {
        return Ok(0);
    }
    pool_provide(pool, trader, amount)?;
    Ok(amount)
}

/// Burns `shares` of the trader's USDPR. Their worth is owed in USDC and joins
/// the queue; it is paid into the USDC balance at once when the pool holds it
/// and nobody is ahead. Returns (value owed, USDC paid now).
pub fn pool_redeem(pool: &mut Ledger, trader: &mut Trader, shares: u64) -> Result<(u64, u64)> {
    require!(shares > 0, Fault::Amount);
    let value = to_value(shares, pool.usdp_index)?;
    require!(value > 0, Fault::Amount);
    let left = sub(trader.usdp_available, shares)?;
    settle_dividends(trader, pool.usdp_index);
    trader.usdp_available = left;
    pool.usdp_shares = sub(pool.usdp_shares, shares)?;

    // The tail entry grows when it is this owner's; otherwise a new one.
    let len = pool.queue_len as usize;
    let tail = (pool.queue_head as usize + len + QUEUE_LEN - 1) % QUEUE_LEN;
    if len > 0 && pool.queue[tail].owner == trader.owner {
        pool.queue[tail].amount = add(pool.queue[tail].amount, value)?;
    } else {
        require!(len < QUEUE_LEN, Fault::Queue);
        pool.queue[(pool.queue_head as usize + len) % QUEUE_LEN] = Redemption { owner: trader.owner, amount: value };
        pool.queue_len += 1;
    }
    pool.debt = add(pool.debt, value)?;
    trader.usdc_queued = add(trader.usdc_queued, value)?;
    Ok((value, pool_pay_queue(pool, trader)?))
}

/// Pays the head of the queue out of the pool into the trader's USDC balance
/// while this trader is the one at the head. Returns the USDC paid.
pub fn pool_pay_queue(pool: &mut Ledger, trader: &mut Trader) -> Result<u64> {
    let mut paid = 0;
    while pool.queue_len > 0 && pool.pool_usdc > 0 {
        let head = pool.queue_head as usize % QUEUE_LEN;
        if pool.queue[head].owner != trader.owner {
            break;
        }
        let amount = pool.queue[head].amount.min(pool.pool_usdc);
        pool.queue[head].amount -= amount;
        pool.pool_usdc -= amount;
        pool.debt = sub(pool.debt, amount)?;
        paid = add(paid, amount)?;
        if pool.queue[head].amount > 0 {
            break;
        }
        pool.queue[head] = Redemption::default();
        pool.queue_head = ((head + 1) % QUEUE_LEN) as u32;
        pool.queue_len -= 1;
    }
    trader.usdc_available = add(trader.usdc_available, paid)?;
    trader.usdc_redeemed = add(trader.usdc_redeemed, paid)?;
    trader.usdc_queued = sub(trader.usdc_queued, paid)?;
    Ok(paid)
}

// =====================================================================
// Base: withdrawals, and the pool's totals at a save
// =====================================================================
//
// Base no longer settles results: they are final on the rollup. A committed
// Trader tells base only what left the trading account for the wallet, as two
// cumulative counters: USDC, and USDPR in shares.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ApplyOutcome {
    /// USDC withdrawal this snapshot recorded, and USDC to send now.
    pub usdc_withdrawn: u64,
    pub usdc_paid: u64,
    /// USDPR withdrawal this snapshot recorded, and shares to mint now.
    pub usdp_withdrawn: u64,
    pub usdp_minted: u64,
}

/// New amount since the last applied value; an older snapshot yields 0.
fn fresh(committed: u64, applied: u64) -> u64 {
    committed.saturating_sub(applied)
}

/// `apply_snapshot_with` for an owner whose token accounts can be paid.
pub fn apply_snapshot(config: &mut Config, custody: &mut Custody, snap: &TraderSnapshot) -> Result<ApplyOutcome> {
    apply_snapshot_with(config, custody, snap, true, true)
}

/// Applies a committed Trader's withdrawals. Idempotent: both are deltas of
/// monotonic counters, so a replay or an older snapshot does nothing new. The
/// caller performs the returned transfer and mint. With `usdc_payable` or
/// `usdp_payable` false (the owner's token account is missing, frozen or not
/// theirs) the withdrawal is recorded all the same and waits in
/// `withdraw_due` / `usdp_due`.
pub fn apply_snapshot_with(
    config: &mut Config,
    custody: &mut Custody,
    snap: &TraderSnapshot,
    usdc_payable: bool,
    usdp_payable: bool,
) -> Result<ApplyOutcome> {
    require!(snap.usdc_credited <= custody.usdc_deposited, Fault::Snapshot);
    require!(snap.usdp_credited <= custody.usdp_deposited, Fault::Snapshot);
    let mut out = ApplyOutcome::default();
    out.usdc_withdrawn = fresh(snap.usdc_withdrawn, custody.applied_usdc_withdrawn);
    custody.withdraw_due = add(custody.withdraw_due, out.usdc_withdrawn)?;
    out.usdp_withdrawn = fresh(snap.usdp_withdrawn, custody.applied_usdp_withdrawn);
    custody.usdp_due = add(custody.usdp_due, out.usdp_withdrawn)?;
    custody.applied_usdc_withdrawn = custody.applied_usdc_withdrawn.max(snap.usdc_withdrawn);
    custody.applied_usdp_withdrawn = custody.applied_usdp_withdrawn.max(snap.usdp_withdrawn);

    if usdc_payable && custody.withdraw_due > 0 {
        // Paid out of what the vault holds for the rollup's books.
        config.custody_usdc = config.custody_usdc.checked_sub(custody.withdraw_due).ok_or(Fault::Funds)?;
        out.usdc_paid = custody.withdraw_due;
        custody.withdraw_due = 0;
    }
    if usdp_payable {
        out.usdp_minted = custody.usdp_due;
        custody.usdp_due = 0;
    }
    Ok(out)
}

fn synced_mut(config: &mut Config, bucket: usize) -> &mut u64 {
    match bucket {
        1 => &mut config.synced_operations,
        2 => &mut config.synced_burn,
        3 => &mut config.synced_sdice_rewards,
        4 => &mut config.synced_sdice_burn,
        _ => &mut config.synced_gas,
    }
}

/// What a save brings over from the pool: the bucket amounts that are new
/// since the last one move out of the books' USDC into `Config.pending`, and
/// the mirrors (the pool's USDC, every USDPR share, the index) are refreshed.
/// Idempotent: the ledger's bucket totals are cumulative. Returns the USDC
/// moved to the buckets.
pub fn sync_pool(config: &mut Config, ledger: &Ledger) -> Result<u64> {
    let mut moved = 0;
    for bucket in 1..6 {
        let total = ledger.buckets[bucket];
        let synced = synced_mut(config, bucket);
        let new = total.saturating_sub(*synced);
        *synced = (*synced).max(total);
        config.pending[bucket] = add(config.pending[bucket], new)?;
        moved = add(moved, new)?;
    }
    config.custody_usdc = config.custody_usdc.checked_sub(moved).ok_or(Fault::Funds)?;
    config.treasury = ledger.pool_usdc;
    config.usdp_shares = ledger.usdp_shares as u128;
    config.usdp_index = ledger.usdp_index as u128;
    config.total_rewards = ledger.total_rewards;
    Ok(moved)
}

// =====================================================================
// Base: closing a trader, and setting one up over a kept custody
// =====================================================================

/// What `close_trader` requires of an undelegated trader: flat, nothing on
/// the rollup balance or owed by the queue, and both withdrawal counters
/// applied to the custody, so closing it destroys nothing.
pub fn check_closable(trader: &Trader, custody: &Custody) -> Result<()> {
    require!(open_count(trader) == 0, Fault::Positions);
    require!(
        trader.usdc_available == 0 && trader.usdp_available == 0 && trader.usdc_queued == 0,
        Fault::Balance
    );
    let settled = trader.usdc_withdrawn == custody.applied_usdc_withdrawn
        && trader.usdp_withdrawn == custody.applied_usdp_withdrawn;
    require!(settled, Fault::Unsettled);
    Ok(())
}

/// True when a custody holds nothing: every deposit was credited to `trader`
/// and nothing is still to be sent to the owner.
pub fn custody_empty(custody: &Custody, trader: &Trader) -> bool {
    custody.usdc_deposited == trader.usdc_credited
        && custody.usdp_deposited == trader.usdp_credited
        && custody.withdraw_due == 0
        && custody.usdp_due == 0
}

/// Remembers, in a custody that is kept, what the trader being closed had
/// been credited with.
pub fn keep_custody(custody: &mut Custody, trader: &Trader) {
    custody.credited_usdc = trader.usdc_credited;
    custody.credited_usdp = trader.usdp_credited;
}

/// Seeds a new trader from the custody it is set up over: its counters
/// continue where the closed trader left them, so the first sync credits
/// exactly the deposits that trader never saw, and `apply` sees only new
/// withdrawals. A new custody seeds zeros. Refuses a custody with a
/// withdrawal still to be sent.
pub fn seed_trader(trader: &mut Trader, custody: &Custody) -> Result<()> {
    require!(custody.withdraw_due == 0 && custody.usdp_due == 0, Fault::Unreconciled);
    require!(
        custody.credited_usdc <= custody.usdc_deposited && custody.credited_usdp <= custody.usdp_deposited,
        Fault::Unreconciled
    );
    trader.usdc_credited = custody.credited_usdc;
    trader.usdp_credited = custody.credited_usdp;
    trader.usdc_withdrawn = custody.applied_usdc_withdrawn;
    trader.usdp_withdrawn = custody.applied_usdp_withdrawn;
    Ok(())
}

// =====================================================================
// The shared ledger: saves
// =====================================================================

/// Writes the trader's balances into the ledger after a change, counting
/// `lost` towards the next save. Uses the owner's entry, else a free one, else
/// one that is already saved. Returns false when every entry is waiting to be
/// saved (the balances are still on the trader; only the backup is skipped).
pub fn ledger_record(ledger: &mut Ledger, trader: &Trader, lost: u64, now: i64) -> bool {
    ledger.dirty_usd = ledger.dirty_usd.saturating_add(lost);
    if ledger.dirty_since == 0 {
        ledger.dirty_since = now;
    }
    let (mut own, mut free, mut saved) = (None, None, None);
    for i in 0..LEDGER_ENTRIES {
        match ledger.flags[i] {
            0 => free = free.or(Some(i)),
            flag => {
                if ledger.entries[i].owner == trader.owner {
                    own = Some(i);
                    break;
                }
                if flag == 1 {
                    saved = saved.or(Some(i));
                }
            }
        }
    }
    let Some(i) = own.or(free).or(saved) else { return false };
    let margin = |collateral: u8| -> u64 {
        trader.slots.iter().filter(|s| s.state == SLOT_OPEN && s.collateral == collateral).map(|s| s.margin).sum()
    };
    ledger.entries[i] = LedgerEntry {
        owner: trader.owner,
        generation: trader.custody_generation,
        usdc: trader.usdc_available.saturating_add(margin(USDC)),
        usdp_shares: trader.usdp_available,
        usdp_locked: margin(USDPR),
        usdc_queued: trader.usdc_queued,
    };
    ledger.flags[i] = 2;
    true
}

/// True when the ledger must be saved: the losses recorded since the last
/// save are worth `SAVE_LOSS_LAMPORTS` of SOL at `sol_price`. Without a price
/// it is not due.
pub fn ledger_due(ledger: &Ledger, sol_price: Option<u64>) -> bool {
    if ledger.dirty_since == 0 {
        return false;
    }
    sol_price
        .and_then(|price| lamports_to_usd(SAVE_LOSS_LAMPORTS, price).ok())
        .is_some_and(|need| need > 0 && ledger.dirty_usd >= need)
}

/// Marks a save: everything recorded is in this commit. Stores the SOL price
/// the save read, for the conversion on base.
pub fn ledger_save(ledger: &mut Ledger, now: i64, sol_price: Option<u64>) {
    for flag in ledger.flags.iter_mut().filter(|flag| **flag == 2) {
        *flag = 1;
    }
    ledger.saved_at = now;
    ledger.saves = ledger.saves.saturating_add(1);
    ledger.dirty_usd = 0;
    ledger.dirty_since = 0;
    ledger.ops_usd = 0;
    ledger.sol_price = sol_price.unwrap_or(0);
}

/// What one conversion moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Conversion {
    /// USDC leaving the operations bucket.
    pub usd: u64,
    /// Lamports to the operator and to the save-fee reservoir.
    pub operator: u64,
    pub reservoir: u64,
}

/// Converts `pending` USD of operations share at `sol_price`, limited to the
/// `reserve` lamports the venue can sell. None when that is under
/// `CONVERT_DUST_USD`.
pub fn conversion(pending: u64, reserve: u64, sol_price: u64) -> Result<Option<Conversion>> {
    if sol_price == 0 {
        return Ok(None);
    }
    let want = math::div(pending as u128, LAMPORT_USD_DIVISOR, sol_price as u128)?;
    let (usd, lamports) =
        if want <= reserve { (pending, want) } else { (lamports_to_usd(reserve, sol_price)?.min(pending), reserve) };
    if usd < CONVERT_DUST_USD || lamports == 0 {
        return Ok(None);
    }
    let reservoir = lamports / 100 * RESERVOIR_PERCENT + lamports % 100 * RESERVOIR_PERCENT / 100;
    Ok(Some(Conversion { usd, operator: lamports - reservoir, reservoir }))
}
