//! Accounts, argument structs, events and errors.
use anchor_lang::prelude::*;

// ----- base accounts (never delegated) -----

#[account]
#[derive(InitSpace, Default, Debug)]
pub struct Config {
    pub admin: Pubkey,
    pub usdc_mint: Pubkey,
    pub usdc_vault: Pubkey,
    pub sol_vault: Pubkey,
    pub paused: bool,
    /// Not a limit any more: the largest position follows the pool
    /// (`POOL_POSITION_MULTIPLE`). Kept for the account layout and the
    /// `update_config` parameters.
    pub max_margin_usd: u64,
    pub min_entry_usd: u64,
    pub max_leverage: u16,
    /// The pool's USDC as of the last save (a mirror: the pool's books are in
    /// the ledger, on the rollup).
    pub treasury: u64,
    /// Split buckets 1 to 5 as last brought over from the ledger (its totals
    /// are cumulative; a save moves what is new into `pending`).
    pub synced_operations: u64,
    pub synced_burn: u64,
    pub synced_sdice_rewards: u64,
    /// Production split buckets: 0 unused (rewards raise the USDPR index on
    /// the rollup), 1 operations, 2 perps_burn, 3 sdice_rewards,
    /// 4 sdice_burn, 5 gas. All held as USDC.
    pub pending: [u64; 6],
    /// Mirrors of the ledger as of the last save: every USDPR share (wallets
    /// and trading accounts) and what one share is worth in USDC times
    /// `SCALE`. The mint shows the index as its multiplier.
    pub usdp_shares: u128,
    pub usdp_index: u128,
    pub synced_sdice_burn: u64,
    pub total_rewards: u64,
    pub synced_gas: u64,
    /// Devnet SOL->USDC conversion fixture. USD reserve lives in usdc_vault,
    /// SOL reserve in sol_vault; neither is payout inventory.
    pub amm_usd: u64,
    pub amm_sol: u64,
    pub reserved_a: u64,
    /// USDC the vault holds for the rollup's books: the traders' balances and
    /// the pool together. Deposits add to it, withdrawals and the buckets a
    /// save brings over take from it.
    pub custody_usdc: u64,
    pub reserved_b: u64,
    pub faucet_amount: u64,
    pub faucet_interval: i64,
    pub reserved_c: u64,
    pub bump: u8,
    pub usdc_vault_bump: u8,
    pub sol_vault_bump: u8,
}

#[account]
#[derive(InitSpace)]
pub struct SolVault {
    pub bump: u8,
}

#[derive(AnchorSerialize, AnchorDeserialize, InitSpace, Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct BaseClaim {
    /// 0 = empty.
    pub rank: u64,
    pub amount: u64,
    pub remaining: u64,
}

#[account]
#[derive(InitSpace, Default, Debug)]
pub struct Custody {
    pub owner: Pubkey,
    /// USDC deposited, ever. The rollup credits what is new.
    pub usdc_deposited: u64,
    /// USDPR deposited from the wallet, ever, in shares.
    pub usdp_deposited: u64,
    /// What a trader closed over this custody had been credited with, so a
    /// new trader is credited only what came after.
    pub credited_usdc: u64,
    pub credited_usdp: u64,
    pub reserved_0: u64,
    pub reserved_1: u64,
    /// Cumulative withdrawals last applied from the committed Trader: USDC,
    /// and USDPR in shares.
    pub applied_usdc_withdrawn: u64,
    pub applied_usdp_withdrawn: u64,
    pub reserved_2: u64,
    /// The custody's generation tag: set when the custody is created and
    /// copied into its owner's ledger entry.
    pub legacy_last_claim_id: u64,
    pub reserved_claims: [BaseClaim; 15],
    pub reserved_3: u64,
    pub reserved_4: u64,
    /// Applied USDC withdrawals not yet sent to the owner (their token
    /// account could not be paid).
    pub withdraw_due: u64,
    pub reserved_a: u128,
    pub reserved_b: u128,
    pub reserved_c: u128,
    /// Applied USDPR withdrawals (shares) not yet minted to the owner's wallet.
    pub usdp_due: u64,
    pub reserved_d: u64,
    pub reserved_5: u64,
    pub bump: u8,
}

/// One owner's balances in the shared ledger, as of their last result: what a
/// save backs up on Solana. 72 bytes, no implicit padding.
#[zero_copy]
#[derive(Default, Debug, PartialEq, Eq)]
pub struct LedgerEntry {
    pub owner: Pubkey,
    /// `Custody.legacy_last_claim_id` of the custody this belongs to.
    pub generation: u64,
    /// USDC: the free balance plus the margins of open USDC positions.
    pub usdc: u64,
    /// USDPR shares held.
    pub usdp_shares: u64,
    /// USD value in open positions that were opened with USDPR.
    pub usdp_locked: u64,
    /// USDC still owed by the redemption queue.
    pub usdc_queued: u64,
}

/// A redemption waiting for the pool to hold its USDC. 40 bytes.
#[zero_copy]
#[derive(Default, Debug, PartialEq, Eq)]
pub struct Redemption {
    pub owner: Pubkey,
    pub amount: u64,
}

/// The shared ledger, delegated to the ER: the pool's books and a backup of
/// every owner's balances. The pool lives here, next to the trades, so a
/// result and everything it does to the pool happen in one instruction. A
/// save commits it to Solana, paid from its own lamports.
#[account(zero_copy)]
pub struct Ledger {
    pub bump: u8,
    pub _pad: [u8; 7],
    /// Losses recorded since the last save (USD).
    pub dirty_usd: u64,
    /// When the first unsaved change was recorded; 0 = nothing unsaved.
    pub dirty_since: i64,
    pub saved_at: i64,
    pub saves: u64,

    /// The pool: USDC that backs USDPR.
    pub pool_usdc: u64,
    /// Every USDPR share: trading accounts and wallets.
    pub usdp_shares: u64,
    /// What one share is worth in USDC, times `SCALE`. Starts at `SCALE` and
    /// only rises: the rewards share of every loss raises it at once.
    pub usdp_index: u64,
    /// USD value held by open positions that were opened with USDPR (their
    /// shares are retired while the position is open).
    pub usdp_locked: u64,
    /// USDC owed to the redemption queue.
    pub debt: u64,
    /// Rewards that have raised the index, ever.
    pub total_rewards: u64,
    /// Cumulative split buckets, USDC that left the pool: 1 operations,
    /// 2 perps_burn, 3 sdice_rewards, 4 sdice_burn, 5 gas (0 unused). A save
    /// brings what is new over to `Config.pending`. Nothing is added to 5 any
    /// more: the USDC for the platform's SOL costs stays here, in `costs_usdc`.
    pub buckets: [u64; 6],
    /// The redemption queue, first in, first out: a ring starting at
    /// `queue_head` with `queue_len` entries.
    pub queue_head: u32,
    pub queue_len: u32,
    pub queue: [Redemption; crate::QUEUE_LEN],

    /// Per entry: 0 free, 1 saved (may be reused), 2 changed since the last save.
    pub flags: [u8; crate::LEDGER_ENTRIES],
    pub entries: [LedgerEntry; crate::LEDGER_ENTRIES],
    /// SOL price the last save read from the SOL feed, for the conversion on
    /// base (`lamports * price / LAMPORT_USD_DIVISOR` = USD); 0 = none.
    pub sol_price: u64,
    /// Operations share (1% of losses) recorded since the last save.
    pub ops_usd: u64,
    /// USDPR shares minted for the owner amount of losses that `claim_owner` has
    /// not moved to a trading account yet. They are part of `usdp_shares` and
    /// earn like any USDPR.
    pub owner_shares: u64,
    /// USDC set aside for the platform's SOL costs and not spent yet: the costs
    /// share of every loss and what fee swaps were paid. `sell_sol` pays for
    /// SOL out of it, so whoever brings the Reserve SOL is paid from here.
    pub costs_usdc: u64,
    /// Lamports `sell_sol` has bought, ever.
    pub sol_bought: u64,
    pub reserved: [u64; 1],
}

#[account]
#[derive(InitSpace)]
pub struct FaucetRecord {
    pub last: i64,
    pub bump: u8,
}

// ----- ER accounts (created on base, then delegated) -----

#[derive(AnchorSerialize, AnchorDeserialize, InitSpace, Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Slot {
    pub state: u8,
    pub market: u8,
    pub long: bool,
    pub collateral: u8,
    pub leverage: u16,
    /// Collateral atoms (USDC atoms or lamports).
    pub margin: u64,
    pub entry_usd: u64,
    /// Entry price, PX scale.
    pub entry: u64,
    pub bust: u64,
    /// 0 = none.
    pub stop: u64,
    /// 0 = none.
    pub take: u64,
    pub opened_at: i64,
    pub nonce: u64,
}

/// Field order matters: `TraderSnapshot` decodes the prefix up to `layout`.
/// The account keeps its pre-settle-at-cash-out size (`reserved`).
#[account]
#[derive(InitSpace, Default, Debug)]
pub struct Trader {
    pub owner: Pubkey,
    pub usdc_mint: Pubkey,
    pub owner_usdc: Pubkey,
    pub bump: u8,
    pub crank: Pubkey,
    pub crank_generation: u32,
    pub crank_active: bool,
    pub usdc_credited: u64,
    pub usdp_credited: u64,
    pub usdc_available: u64,
    pub usdp_available: u64,
    /// Dividends paid on this account's USDPR, cumulative, in USD atoms,
    /// counted up to `dividend_index` (`logic::settle_dividends`). The pool
    /// pays a dividend by raising the USDPR index, so nothing moves in this
    /// account when one is paid: this is the record of it. (These bytes were
    /// `usdc_lost`, unused since the USDPR model.)
    pub dividends: u64,
    pub usdp_lost: u64,
    pub usdc_withdrawn: u64,
    pub usdp_withdrawn: u64,
    /// Cumulative SOL losses valued in USD at the oracle when realized.
    pub usdc_swapped: u64,
    /// Cumulative winnings (USDC) credited to `usdc_available` by winning
    /// closes. Spendable on the rollup at once; base funds them from the
    /// treasury when the next commit is applied.
    pub usdp_won: u64,
    /// `SETTLE_LAYOUT` once this program version has adopted the trader;
    /// until then `usdp_won .. reserved` are the bytes of the old claim list.
    pub layout: u64,
    /// Commits this program version has sent for the trader (MagicBlock
    /// prices commits by their number within a delegation; a trader delegated
    /// before settle-at-cash-out has more than this says).
    pub commits: u64,
    /// When the oldest unsettled result was recorded; 0 = nothing unsettled.
    pub dirty_since: i64,
    /// Last open or close.
    pub last_activity_ts: i64,
    /// 1 once `close_account` has cashed the trader out and sent it back to
    /// base: anyone may then run `close_trader`. Cleared by `sync` and `open`.
    /// Not part of the fingerprint.
    pub closing: u64,
    /// `watch`: market index + 1 (0 = none), the price seen and when.
    pub watch_market: u64,
    pub watch_price: u64,
    pub watch_seen: i64,
    /// Per slot: the last price its open or a tick saw, and when it last changed.
    pub slot_price: [u64; 8],
    pub slot_changed: [i64; 8],
    /// `Custody.legacy_last_claim_id` as of the last sync: the tag that ties
    /// this trader's ledger entry to one custody.
    pub custody_generation: u64,
    /// USDC turned into USDPR with `provide`, USDC the redemption queue has
    /// paid back, and USDC it still owes (all cumulative but the last).
    pub usdc_provided: u64,
    pub usdc_redeemed: u64,
    pub usdc_queued: u64,
    /// Lamports the last `swap_fee` put in this account for its next commit,
    /// not spent yet: one swap per commit. Cleared when the account commits.
    pub fee_prepaid: u64,
    /// How much of the deposited USDC (`usdc_credited`, cumulative) has been
    /// turned into USDPR. Deposits are credited wherever the trader is touched
    /// and turned at the next instruction that holds the pool.
    pub usdc_flipped: u64,
    /// When `courier_withdraw` last sent this trader's withdrawals to Solana
    /// by courier (0 = never). The trader's own commit is in `last_commit_ts`.
    pub relayed_at: i64,
    pub slots: [Slot; 8],
    pub nonce: u64,
    /// The USDPR index `dividends` is counted up to. Brought to the pool's
    /// index before every change of `usdp_available`. Anything outside
    /// `SCALE..=index` (0 in a new account, or the bytes of the claim id that
    /// used to be here) means the record has not started.
    pub dividend_index: u64,
    pub last_commit_ts: i64,
    pub committed_fingerprint: u64,
    pub realized_pnl_usd: i64,
    pub trades: u32,
    pub wins: u32,
}

/// The prefix of `Trader` that `apply` needs, decoded from the committed copy
/// (DLP-owned) or the undelegated account without materialising the slots on
/// the SBF stack.
#[derive(AnchorDeserialize, Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct TraderSnapshot {
    pub owner: Pubkey,
    pub usdc_mint: Pubkey,
    pub owner_usdc: Pubkey,
    pub bump: u8,
    pub crank: Pubkey,
    pub crank_generation: u32,
    pub crank_active: bool,
    pub usdc_credited: u64,
    pub usdp_credited: u64,
    pub usdc_available: u64,
    pub usdp_available: u64,
    pub dividends: u64,
    pub usdp_lost: u64,
    pub usdc_withdrawn: u64,
    pub usdp_withdrawn: u64,
    pub usdc_swapped: u64,
    pub usdp_won: u64,
    pub layout: u64,
}

impl TraderSnapshot {
    /// Winnings this committed copy carries: none unless this program version
    /// wrote it (`SETTLE_LAYOUT`).
    pub fn winnings(&self) -> u64 {
        if self.layout == crate::SETTLE_LAYOUT {
            self.usdp_won
        } else {
            0
        }
    }

    /// Decodes a serialized `Trader` account (discriminator checked).
    pub fn decode(data: &[u8]) -> Result<Self> {
        let disc = Trader::DISCRIMINATOR;
        require!(data.len() >= disc.len() && &data[..disc.len()] == disc, crate::state::Fault::Snapshot);
        let mut body = &data[disc.len()..];
        TraderSnapshot::deserialize(&mut body).map_err(|_| error!(Fault::Snapshot))
    }
}

/// A courier: the second road from the rollup to Solana.
///
/// Solana pays a withdrawal when the trader's account, committed by
/// MagicBlock, shows it. MagicBlock can stop delivering the commits of one
/// account while it keeps delivering everyone else's (mainnet SDICE, December
/// 2026). A courier is a small delegated account that carries one owner's
/// withdrawal totals in its own commit, so a withdrawal never depends on one
/// account's deliveries. Anyone may create a courier, and one that stops
/// delivering is simply left behind for another. Solana pays from whichever
/// road arrives first; the totals are cumulative, so the other one changes
/// nothing (`logic::apply_snapshot_with`).
#[account]
#[derive(InitSpace, Default, Debug)]
pub struct Courier {
    pub index: u32,
    pub bump: u8,
    /// Messages this courier has sent (MagicBlock prices commits by their
    /// number within a delegation).
    pub sends: u64,
    /// Rollup time of the message it carries; 0 = none yet.
    pub sent_at: i64,
    /// The message: `owner`'s trader counters as of `sent_at`, for the custody
    /// with this generation tag (`Custody.legacy_last_claim_id`).
    pub owner: Pubkey,
    pub generation: u64,
    pub usdc_credited: u64,
    pub usdp_credited: u64,
    pub usdc_withdrawn: u64,
    pub usdp_withdrawn: u64,
    /// What one USDPR share was worth on the rollup when the message was
    /// loaded (the ledger's index, times `SCALE`): the delivery shows it on
    /// the mint before it pays, so a wallet shows USDPR at what it is worth.
    /// 0 = none carried (a `relay`, which does not read the ledger, or a
    /// message written before this field: it was the first of four spare
    /// words, so the account is the size it always was).
    pub usdp_index: u64,
    pub reserved: [u64; 3],
}

impl Courier {
    /// The message as the snapshot `apply` settles from.
    pub fn snapshot(&self, usdc_mint: Pubkey) -> TraderSnapshot {
        TraderSnapshot {
            owner: self.owner,
            usdc_mint,
            usdc_credited: self.usdc_credited,
            usdp_credited: self.usdp_credited,
            usdc_withdrawn: self.usdc_withdrawn,
            usdp_withdrawn: self.usdp_withdrawn,
            layout: crate::SETTLE_LAYOUT,
            ..TraderSnapshot::default()
        }
    }
}

/// Zero-copy (`repr(C)`, explicit padding): Book is too large to borsh-decode
/// within the 4 KiB SBF stack frame.
#[zero_copy]
#[derive(Default, Debug, PartialEq, Eq)]
pub struct TradeRecord {
    pub owner: Pubkey,
    pub margin_usd: u64,
    pub pnl_usd: i64,
    pub closed_at: i64,
    pub leverage: u16,
    pub market: u8,
    /// 1 = long, 0 = short.
    pub long: u8,
    pub collateral: u8,
    pub reason: u8,
    pub _pad: [u8; 2],
}

#[zero_copy]
#[derive(Default, Debug, PartialEq, Eq)]
pub struct Leader {
    pub owner: Pubkey,
    pub realized_pnl_usd: i64,
    pub trades: u32,
    pub _pad: [u8; 4],
}

#[account(zero_copy)]
#[derive(Default, Debug)]
pub struct Book {
    pub admin: Pubkey,
    /// Total leveraged volume: the notional (the bet times the leverage, USD
    /// atoms) of every position opened since the program began counting
    /// (`logic::count_volume`). (These bytes were the first entry of the legacy
    /// `oi_long`, zero in every Book: nothing changes size.)
    pub total_volume: u64,
    /// Legacy (the four launch markets): no longer read or written. Open
    /// interest and caps live in the `Markets` registry.
    pub oi_long: [u64; 3],
    pub oi_short: [u64; 4],
    /// Legacy, see `oi_long`.
    pub oi_cap: [u64; 4],
    pub recent: [TradeRecord; 32],
    /// Sorted by realized PnL, descending; empty entries have a default owner.
    pub leaders: [Leader; 10],
    pub total_trades: u64,
    pub recent_head: u32,
    pub bump: u8,
    pub _pad: [u8; 3],
}

/// One listed MagicBlock feed. 64 bytes, no implicit padding.
#[zero_copy]
#[derive(Default, Debug, PartialEq, Eq)]
pub struct Market {
    /// Oracle PDA `["price_feed", "pyth-lazer", lazer_id]` under `ORACLE_PROGRAM`.
    pub feed: Pubkey,
    /// USD notional (6 decimals) per side.
    pub oi_long: u64,
    pub oi_short: u64,
    /// Per side; 0 = unlimited.
    pub oi_cap: u64,
    pub lazer_id: u32,
    /// 0 = use `Config.max_leverage`.
    pub max_leverage: u16,
    /// Decimals of the raw price (the Pyth exponent, negated). The feed
    /// account's own decimals field is never trusted.
    pub exponent: u8,
    /// `MARKET_LISTED | MARKET_OPEN | MARKET_VOID`.
    pub flags: u8,
}

impl Market {
    pub fn listed(&self) -> bool {
        self.flags & crate::MARKET_LISTED != 0
    }

    pub fn open(&self) -> bool {
        self.listed() && self.flags & crate::MARKET_OPEN != 0
    }

    /// Voided by the admin after its feed stopped: exits settle at entry.
    pub fn void(&self) -> bool {
        self.listed() && self.flags & crate::MARKET_VOID != 0
    }
}

/// Market registry, PDA `["markets"]` (`MARKETS_ADDRESS`). The index of an
/// entry is the `u8` market of slots, records and events. Zero-copy: never
/// materialised on the SBF stack.
#[account(zero_copy)]
#[derive(Debug)]
pub struct Markets {
    /// Listed entries are `0..count`.
    pub count: u16,
    pub bump: u8,
    pub _pad: [u8; 5],
    pub entries: [Market; 256],
}

const _: () = assert!(std::mem::size_of::<Market>() == 64);
const _: () = assert!(std::mem::size_of::<Markets>() == 8 + 64 * crate::MAX_MARKETS);

impl Markets {
    /// Account size including the discriminator (16,400 bytes).
    pub const SPACE: usize = 8 + std::mem::size_of::<Markets>();

    /// The entry at `index` if it is listed.
    pub fn listed(&self, index: u8) -> Option<&Market> {
        let entry = self.entries.get(index as usize)?;
        ((index as u16) < self.count && entry.listed()).then_some(entry)
    }
}
// ----- instruction arguments -----

#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, Debug, Default)]
pub struct InitParams {
    pub max_margin_usd: u64,
    pub min_entry_usd: u64,
    pub max_leverage: u16,
    pub faucet_amount: u64,
    pub faucet_interval: i64,
    pub amm_usd: u64,
    pub amm_sol: u64,
}

/// One `add_markets` entry; its feed account is passed in `remaining_accounts`.
#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NewMarket {
    pub lazer_id: u32,
    /// Pyth exponent, negated (decimals of the raw price); at most `MAX_EXPONENT`.
    pub exponent: u8,
    /// 0 = use `Config.max_leverage`.
    pub max_leverage: u16,
    /// Per side; 0 = unlimited.
    pub oi_cap: u64,
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, Debug, Default)]
pub struct ParamsArgs {
    pub paused: bool,
    pub max_margin_usd: u64,
    pub min_entry_usd: u64,
    pub max_leverage: u16,
    pub faucet_amount: u64,
    pub faucet_interval: i64,
}

// ----- events -----

#[event]
pub struct Deposited {
    pub owner: Pubkey,
    pub collateral: u8,
    pub amount: u64,
}

#[event]
pub struct Applied {
    pub owner: Pubkey,
    /// USDC withdrawal this snapshot recorded, USDC sent to the owner now and
    /// USDC still waiting to be sent.
    pub usdc_withdrawn: u64,
    pub usdc_paid: u64,
    pub usdc_due: u64,
    /// USDPR withdrawal this snapshot recorded, shares minted to the owner's
    /// wallet now and shares still waiting to be minted.
    pub usdp_withdrawn: u64,
    pub usdp_minted: u64,
    pub usdp_due: u64,
}

/// `swap_fee`: the trader paid `paid` (USDC atoms, or USDPR shares) worth `usd`
/// for `lamports` of SOL from the platform's SOL on the rollup.
#[event]
pub struct FeeSwapped {
    pub owner: Pubkey,
    pub collateral: u8,
    pub paid: u64,
    pub usd: u64,
    pub lamports: u64,
}

/// `claim_owner` moved owner USDPR from the pool's books to a trading account.
#[event]
pub struct OwnerPaid {
    pub trader: Pubkey,
    pub shares: u64,
    pub usdp_index: u128,
}

#[event]
pub struct Provided {
    pub owner: Pubkey,
    pub usdc: u64,
    /// USDPR shares minted.
    pub shares: u64,
    pub usdp_index: u128,
}

#[event]
pub struct Redeemed {
    pub owner: Pubkey,
    /// USDPR shares burned and the USDC they are worth.
    pub shares: u64,
    pub usdc: u64,
    /// USDC paid into the USDC balance now; the rest waits in the queue.
    pub paid: u64,
    pub usdp_index: u128,
}

#[event]
pub struct OperationsConverted {
    /// USDC taken from the operations bucket.
    pub usd: u64,
    pub sol_price: u64,
    /// Lamports paid to the operator and to the save-fee reservoir.
    pub operator: u64,
    pub reservoir: u64,
}

#[event]
pub struct LedgerFilled {
    pub lamports: u64,
}

/// `owner` sold `lamports` of SOL to the Reserve for `usd` USDC, at the feed
/// `price` times `percent` / 100.
#[event]
pub struct SolSold {
    pub owner: Pubkey,
    pub lamports: u64,
    pub usd: u64,
    pub price: u64,
    pub percent: u64,
}

#[event]
pub struct TraderClosed {
    pub owner: Pubkey,
    /// Lamports of the Trader PDA sent to the owner (rent and unused fee balance).
    pub trader_lamports: u64,
    /// True when the Custody held nothing and was closed too.
    pub custody_closed: bool,
    /// Lamports of the Custody PDA sent to the owner; 0 when it stays.
    pub custody_lamports: u64,
}

#[event]
pub struct ClaimPaid {
    pub owner: Pubkey,
    /// Queued winnings the treasury paid into the custody balance.
    pub amount: u64,
    /// USDC sent to the owner for withdrawals that were waiting.
    pub paid_out: u64,
    pub queue_head: u64,
}

#[event]
pub struct TradeOpened {
    pub owner: Pubkey,
    pub slot: u8,
    pub market: u8,
    pub lazer_id: u32,
    pub long: bool,
    pub collateral: u8,
    pub leverage: u16,
    pub margin: u64,
    pub margin_usd: u64,
    pub entry: u64,
    pub nonce: u64,
}

#[event]
pub struct TradeClosed {
    pub owner: Pubkey,
    pub slot: u8,
    pub market: u8,
    pub lazer_id: u32,
    pub reason: u8,
    pub exit: u64,
    pub pnl_usd: i64,
    /// Winnings added to the rollup balance (0 for a loss).
    pub profit: u64,
    /// `Trader.usdc_available` after the close.
    pub usdc_available: u64,
}

#[event]
pub struct Committed {
    pub trader: Pubkey,
    pub fingerprint: u64,
}

/// A courier was sent to Solana with `owner`'s withdrawal totals.
#[event]
pub struct Relayed {
    pub owner: Pubkey,
    pub courier: Pubkey,
    pub usdc_withdrawn: u64,
    pub usdp_withdrawn: u64,
}

#[event]
pub struct CrankChanged {
    pub trader: Pubkey,
    pub crank: Pubkey,
    pub generation: u32,
    pub active: bool,
}

// ----- errors -----

#[error_code]
pub enum Fault {
    #[msg("Invalid account binding")]
    Binding,
    #[msg("Trading is paused")]
    Paused,
    #[msg("Invalid amount")]
    Amount,
    #[msg("Insufficient funds")]
    Funds,
    #[msg("Arithmetic overflow")]
    Arithmetic,
    #[msg("Invalid SL/TP; stop must be before liquidation")]
    Trigger,
    #[msg("Entry price moved outside the limit")]
    Slippage,
    #[msg("Invalid leverage")]
    Leverage,
    /// Unused since settle-at-cash-out; kept so later codes keep their numbers.
    #[msg("Claim capacity reached; wait for settlement")]
    Capacity,
    #[msg("No free position slot")]
    NoSlot,
    #[msg("Open interest cap reached")]
    OpenInterest,
    #[msg("Minimum hold time not reached")]
    Hold,
    #[msg("Invalid position state")]
    State,
    #[msg("Unauthorized")]
    Unauthorized,
    #[msg("Invalid USDC mint")]
    Mint,
    #[msg("Faucet interval not elapsed")]
    Faucet,
    #[msg("Invalid reserve bucket")]
    Bucket,
    #[msg("Invalid committed trader snapshot")]
    Snapshot,
    #[msg("Oracle price unavailable")]
    Oracle,
    #[msg("Invalid market")]
    Market,
    #[msg("Invalid collateral kind")]
    Collateral,
    #[msg("Invalid parameters")]
    Params,
    #[msg("Price feed too coarse for this leverage")]
    Precision,
    #[msg("Trader is delegated to the rollup")]
    Delegated,
    #[msg("Close every position first")]
    Positions,
    #[msg("Rollup balance is not empty; cash out first")]
    Balance,
    #[msg("Results are not settled on base yet; apply the trader first")]
    Unsettled,
    #[msg("Custody still has queued winnings or a withdrawal to pay")]
    Unreconciled,
    #[msg("This market is not trading right now")]
    Stopped,
    #[msg("The redemption queue is full; try again when it has moved")]
    Queue,
    #[msg("This position is larger than the pool allows: at most 10 times its USDC")]
    PoolLimit,
    #[msg("Solana already has every withdrawal of this account")]
    NothingToRelay,
    #[msg("The withdrawal was sent a moment ago; a courier may carry it once it is late")]
    RelayEarly,
    #[msg("This courier carries no message for this account")]
    Courier,
}
