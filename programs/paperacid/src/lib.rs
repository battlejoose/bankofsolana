//! paperacid (the Perpetual Reserve): perps that run with no server.
//!
//! One source, two builds. The default build is the devnet program: test
//! USDC the config can mint, a faucet, and stand-ins for an exchange. With
//! the `mainnet` feature it is the mainnet program: its own address,
//! MagicBlock's US validator, Circle's USDC and none of the stand-ins.
//!
//! The browser signs directly against the MagicBlock ER, the ER reads its own
//! oracle prices, and a per-trader Hydra crank handles liquidation / TP / SL.
//! Wins and losses stay on the rollup balance; a commit settles them on base
//! at cash-out (`withdraw`) or once the trader has gone idle, and its Magic
//! Action (`apply`) reconciles the base-layer custody. USDC is the only
//! collateral accepted (`deposit` and `open` refuse SOL); SOL pays the
//! network from the trader PDA's fee balance.
//! Spec: `docs/PAPERACID-PROGRAM-SPEC.md`.
#![allow(deprecated)]

use anchor_lang::prelude::*;
use anchor_lang::derive_program_address;
use ephemeral_rollups_sdk::anchor::ephemeral;

pub mod base;
pub mod er;
pub mod logic;
pub mod oracle;
pub mod state;
#[cfg(test)]
mod tests;

pub use base::*;
pub use er::*;
pub use state::*;

#[cfg(not(feature = "mainnet"))]
declare_id!("DM7KdQuETRhMt3CVRGJxVEcF3KM6Sg7HeZvZC9zW41w4");
#[cfg(feature = "mainnet")]
declare_id!("F4nzhG7BwcRgqc4ZrGc1sEREcQWQpwR3CNBsV5GEkbB1");

/// The SDICE perps program on mainnet: another product. This crate must never be built under its address.
pub const SDICE_PROGRAM: Pubkey = pubkey!("7YWUnPaP5tQjJTC5kZu235P5Qix2VpoJk5rTMgkXeCw7");

const fn same_key(a: &Pubkey, b: &Pubkey) -> bool {
    let (a, b) = (a.as_array(), b.as_array());
    let mut i = 0;
    while i < 32 {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}
const _: () = assert!(!same_key(&ID, &SDICE_PROGRAM), "never build paperacid as the SDICE program");

// ----- external programs and accounts -----

/// The MagicBlock validator every account is delegated to, whose rollup the
/// program runs on: devnet-as on devnet, the US validator on mainnet.
#[cfg(not(feature = "mainnet"))]
pub const VALIDATOR: Pubkey = pubkey!("MAS1Dt9qreoRMQ14YQuhg8UTZMMzDdKhmkZMECCzk57");
#[cfg(feature = "mainnet")]
pub const VALIDATOR: Pubkey = pubkey!("MUS3hc9TCw4cGC12vHNoYcCGzJG1txjgQLZWVoeNHNd");
/// Mainnet takes one USDC: Circle's. (Devnet takes a test mint the config
/// PDA can mint, whatever its address.)
#[cfg(feature = "mainnet")]
pub const USDC_MINT: Pubkey = pubkey!("EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v");
pub const DLP: Pubkey = pubkey!("DELeGGvXpWV2fqJUhqcF5ZSYMS4JTLjteaAMARRSaeSh");
pub const HYDRA_ER: Pubkey = pubkey!("eHyd5BU8QffvHi4GnXwxrK4WpS7pM2x9UGKHBWii7mf");
pub const EPHEMERAL_VAULT: Pubkey = pubkey!("MagicVau1t999999999999999999999999999999999");
pub const MAGIC_PROGRAM: Pubkey = ephemeral_rollups_sdk::consts::MAGIC_PROGRAM_ID;
pub const MAGIC_CONTEXT: Pubkey = ephemeral_rollups_sdk::consts::MAGIC_CONTEXT_ID;
pub const ORACLE_PROGRAM: Pubkey = acidpump_er::oracle::ORACLE_PROGRAM;
pub const INSTRUCTIONS_SYSVAR: Pubkey = solana_instructions_sysvar::ID;
pub const BPF_LOADER_UPGRADEABLE: Pubkey = pubkey!("BPFLoaderUpgradeab1e11111111111111111111111");

const fn pda(seeds: &[&[u8]], program: &Pubkey) -> Pubkey {
    Pubkey::new_from_array(derive_program_address(seeds, program.as_array()).0)
}

/// Validator fee vault used by commits (`["magic-fee-vault", validator]` under the DLP).
pub const MAGIC_FEE_VAULT: Pubkey = pda(&[b"magic-fee-vault", VALIDATOR.as_array()], &DLP);

/// Pyth Lazer ids of the launch markets, which must be the first four
/// registry entries in this order: 0 BTC, 1 ZEC, 2 SOL, 3 ETH.
pub const LAUNCH_LAZER_IDS: [u32; 4] = [1, 66, 6, 2];
/// Feeds of the launch markets (`oracle::feed_address(LAUNCH_LAZER_IDS[i])`).
pub const FEEDS: [Pubkey; 4] = [
    pda(&[b"price_feed", b"pyth-lazer", b"1"], &ORACLE_PROGRAM),
    pda(&[b"price_feed", b"pyth-lazer", b"66"], &ORACLE_PROGRAM),
    pda(&[b"price_feed", b"pyth-lazer", b"6"], &ORACLE_PROGRAM),
    pda(&[b"price_feed", b"pyth-lazer", b"2"], &ORACLE_PROGRAM),
];
/// Registry index of SOL/USD; its entry prices SOL collateral.
pub const SOL_MARKET: u8 = 2;
/// Canonical SOL/USD feed (Pyth Lazer id 6). `sol_oracle` / `sol_feed` are
/// checked against it, and it is fixed in every tick template.
pub const SOL_FEED: Pubkey = FEEDS[2];

// ----- program PDAs -----

pub const CONFIG_ADDRESS: Pubkey = pda(&[b"config"], &ID);
pub const USDC_VAULT_ADDRESS: Pubkey = pda(&[b"usdc-vault"], &ID);
pub const SOL_VAULT_ADDRESS: Pubkey = pda(&[b"sol-vault"], &ID);
pub const BOOK_ADDRESS: Pubkey = pda(&[b"book"], &ID);
/// Market registry (`Markets`): created on base in two steps, then delegated.
pub const MARKETS_ADDRESS: Pubkey = pda(&[b"markets"], &ID);
/// The shared ledger (`Ledger`): every trader's running totals, saved to base
/// with one commit for everyone, paid from its own lamports (the platform's
/// save-fee reservoir).
pub const LEDGER_ADDRESS: Pubkey = pda(&[b"ledger2"], &ID);
/// May claim the operations share of losses (`claim_operations`).
pub const OPERATOR: Pubkey = pubkey!("ELczEiAWnZ4WimPXBoArTeiq4c4x7Y52ud49tSr9q9R5");
/// Owners the ledger can hold between two saves.
pub const LEDGER_ENTRIES: usize = 112;
/// Redemptions the queue can hold.
pub const QUEUE_LEN: usize = 32;
/// The ledger is saved when the losses recorded since the last save are worth
/// this much SOL at the SOL feed's price (2 SOL). Their reservoir share (0.1%,
/// so 0.002 SOL) is what pays for the save, whatever SOL costs. There is no
/// timer: without losses nothing is saved and nothing runs.
pub const SAVE_LOSS_LAMPORTS: u64 = 2_000_000_000;
/// Share of the owner amount of a loss (`logic::loss_shares`, 1% to 5% of it)
/// that is set aside as USDC (bucket 5) and sold for SOL at the next save, to
/// pay what the platform spends in SOL. The rest is the owner's, paid in USDPR.
pub const COSTS_PERCENT: u64 = 10;
/// Share of that SOL sent to the save-fee reservoir: all of it. The operator's
/// wallet is paid in USDPR, not SOL.
pub const RESERVOIR_PERCENT: u64 = 100;
/// The save-fee reservoir: a system-owned PDA holding SOL on Solana. Every
/// conversion pays its share here; `fill_ledger` moves it into the ledger's
/// rollup balance, which pays for the saves.
pub const RESERVOIR_ADDRESS: Pubkey = pda(&[b"reservoir"], &ID);
/// A save carries a `convert_operations` action once the operations share
/// (1% of losses) recorded since the last one reaches this (USD, 6 decimals).
pub const CONVERT_MIN_USD: u64 = 250_000;
/// Base does not convert less than this.
pub const CONVERT_DUST_USD: u64 = 10_000;
/// Base converts at the ledger's SOL price only this long after the save that read it.
pub const CONVERT_PRICE_SECONDS: i64 = 120;
/// Compute budget MagicBlock runs the conversion action with, and its price
/// at the rate of `ACTION_FEE` (5,000 lamports).
pub const CONVERT_ACTION_CU: u32 = 100_000;
pub const CONVERT_ACTION_FEE: u64 = CONVERT_ACTION_CU as u64 * 50_000 / 1_000_000;
/// `fill_ledger` leaves this in the reservoir (its rent and MagicBlock's
/// charge for the transfer) and moves the rest, once the rest reaches
/// `FILL_MIN_LAMPORTS`.
pub const RESERVOIR_FLOOR: u64 = 5_000_000;
pub const FILL_MIN_LAMPORTS: u64 = 30_000_000;
/// The SOL the Reserve aims to hold on the rollup above the ledger's rent: it
/// pays for the saves and is what fee swaps sell. `sell_sol` buys SOL only up
/// to this.
pub const SOL_TARGET_LAMPORTS: u64 = 500_000_000;
/// What `sell_sol` pays for SOL, in percent of the feed price: 105% while the
/// Reserve holds its target, rising evenly to 120% as it runs empty, so the
/// lower its SOL the more it is worth bringing some. Always under
/// `FEE_SWAP_PERCENT` (125%), what it sells SOL for: buying SOL from it and
/// selling it back always loses.
pub const SOL_BUY_MIN_PERCENT: u64 = 105;
pub const SOL_BUY_MAX_PERCENT: u64 = 120;
/// The least SOL one `sell_sol` takes (0.001 SOL).
pub const SOL_SELL_MIN_LAMPORTS: u64 = 1_000_000;
/// MagicBlock's program for moving lamports into a delegated account.
pub const LAMPORTS_PROGRAM: Pubkey = pubkey!("SPLxh1LVZzEkX99H6rqYizhytLWPZVV296zyYDPagv2");
/// The registry's delegation buffer (`["buffer", markets]`), staged at full
/// size by `init_markets` / `extend_markets` and closed by `delegate_markets`.
pub const MARKETS_BUFFER_ADDRESS: Pubkey = pda(&[b"buffer", MARKETS_ADDRESS.as_array()], &ID);
/// This program's ProgramData account; `initialize` requires its upgrade authority.
pub const PROGRAM_DATA_ADDRESS: Pubkey = pda(&[ID.as_array()], &BPF_LOADER_UPGRADEABLE);

// ----- limits -----

pub const MAX_SLOTS: usize = 8;
/// Winnings a custody can hold in the base FIFO queue at once (one claim per
/// settlement the treasury could not pay in full).
pub const BASE_CLAIMS: usize = 15;
pub const RECENT: usize = 32;
pub const LEADERS: usize = 10;
/// Length of the Book's legacy open-interest arrays (no longer read or written).
pub const LEGACY_BOOK_MARKETS: usize = 4;
/// Registry capacity: every value of the `u8` market index.
pub const MAX_MARKETS: usize = 256;
/// Precision rule: an open needs `raw >= MIN_TICKS_PER_BUST * leverage`, so one
/// raw price tick is at most 1% of the distance to the bust price. Listing
/// needs `raw >= MIN_TICKS_PER_BUST` (tradable at 1x at least).
pub const MIN_TICKS_PER_BUST: u64 = 100;
/// Largest exponent (decimals of the raw price) a market may list with; prices
/// are normalised to the 1e12 PX scale.
pub const MAX_EXPONENT: u8 = 12;
/// Feed age accepted when a market is listed (trading uses `oracle::MAX_ORACLE_AGE`).
pub const LISTING_MAX_AGE: i64 = 60;
/// Market flags: LISTED (permanent once set) and OPEN (new entries allowed).
pub const MARKET_LISTED: u8 = 1;
pub const MARKET_OPEN: u8 = 2;
/// Market flag VOID: the admin froze a market whose feed stopped (OPEN must be
/// clear). `close` and the tick then settle each open slot in it at its own
/// entry price (P&L zero, margin returned, nothing won) without reading the feed,
/// so a dead feed can never lock margin or hand a trader a free option.
pub const MARKET_VOID: u8 = 4;
/// Market flag SESSION: the feed only moves while its market trades (metals,
/// stocks) and keeps showing its last price while the market is closed. The
/// true price is then visible elsewhere, so such a market takes a new position
/// only when its price is seen moving (`logic::check_live`), and the tick
/// closes a position once its price has stopped (`logic::slot_stopped`).
pub const MARKET_SESSION: u8 = 8;
/// An open in a SESSION market needs the owner's `watch` of that market from
/// at most this many seconds ago, and a price that has changed since.
pub const LIVE_SECONDS: i64 = 90;
/// The tick closes a position in a SESSION market once its price has not
/// changed for this long.
pub const STOP_SECONDS: i64 = 300;
/// Set in `Trader.crank_generation` by every crank this version creates (12
/// fixed tick accounts plus the covered feeds). A crank created before the
/// multi-market upgrade lacks it and carries the old 14-account template, which
/// fails every tick, so `open` replaces it whatever market the trader holds.
pub const CRANK_TEMPLATE_V2: u32 = 1 << 31;
/// Hydra's account limit for one scheduled instruction.
pub const MAX_SCHEDULED_ACCOUNTS: usize = 32;
/// Fixed accounts at the head of every tick template (`Tick`); the covered
/// feeds follow as remaining accounts.
pub const TICK_FIXED_ACCOUNTS: usize = 12;
/// Most an account may be created at, or grown by, within one instruction.
pub const MAX_ACCOUNT_GROWTH: usize = 10_240;
pub const HOLD_SECONDS: i64 = 5;
pub const CRANK_INTERVAL_SLOTS: u64 = 100;
pub const CRANK_CU_LIMIT: u32 = 600_000;
pub const COMMIT_MIN_SECONDS: i64 = 2;
/// Settle at cash-out: wins and losses stay on the rollup and reach base with
/// the next commit. A withdrawal always commits. The tick commits a trader
/// with unsettled results once it is flat and nothing was opened or closed for
/// `SETTLE_IDLE_SECONDS`, so a trader who walks away still settles ...
pub const SETTLE_IDLE_SECONDS: i64 = 600;
/// ... and, whatever is open, once the oldest unsettled result is this old.
/// The fee budget (`logic::open_settlements`) reserves a settlement for every
/// open position, so the tick can always afford this: a loss cannot be kept
/// from base for longer.
pub const SETTLE_MAX_SECONDS: i64 = 3_600;
pub const ACTION_CU: u32 = 400_000;
/// MagicBlock's price of the `apply` Base Action: 50,000 lamports per million
/// requested compute units (20,000 lamports; measured on devnet-as).
pub const ACTION_FEE: u64 = ACTION_CU as u64 * 50_000 / 1_000_000;
/// Commits of one delegation that carry no live commit fee (MagicBlock fee
/// guide, checked against the mainnet build on 2026-11-19).
pub const FREE_COMMITS: u64 = 25;
/// Live fee per committed account from commit `FREE_COMMITS + 1` on.
pub const LIVE_COMMIT_FEE: u64 = 1_000_000;
/// Price of one commit with its `apply` action once the delegation's free
/// commits are used up (`logic::settle_cost` prices the free ones at the
/// action alone).
pub const SETTLE_COST: u64 = LIVE_COMMIT_FEE + ACTION_FEE;
/// Compute units requested for the `close_trader` Base Action that follows
/// the undelegation scheduled by `close_account`.
pub const CLOSE_ACTION_CU: u32 = 100_000;
/// MagicBlock's price of that action, at the rate of `ACTION_FEE` (5,000 lamports).
pub const CLOSE_ACTION_FEE: u64 = CLOSE_ACTION_CU as u64 * 50_000 / 1_000_000;
/// The least a `withdraw` takes out, in USD: 1 USDC, or USDPR worth 1 USDC
/// (owner's rule). A withdrawal of at least this much can always pay for the
/// fee swap in front of it, which costs a few cents at most. `withdraw_all`
/// and closing the account are exempt, so a smaller remainder is never stuck.
pub const MIN_WITHDRAW_USD: u64 = 1_000_000;
/// What `swap_fee` charges for SOL, in percent of its worth at the SOL feed's
/// price. The margin covers the price moving before the USDC is sold for SOL
/// again and the cost of carrying that SOL back to the rollup, so the SOL the
/// platform sells always comes back with something over.
pub const FEE_SWAP_PERCENT: u64 = 125;
/// Minimum `setup_trader` credit: a crank's rent with room, and the actions of
/// a few withdrawals while commits are free. Nothing is reserved for later:
/// a commit needs its own cost when it is sent, and the owner's wallet can
/// send that then.
pub const MIN_TRADER_CREDIT: u64 = 5 * ACTION_FEE + 60_000;
/// A courier may carry a withdrawal once Solana has not applied it this long
/// after it was sent (the trader's own commit normally arrives in a second or
/// two). Sending one early would only cost its fee: Solana pays once.
pub const RELAY_WAIT_SECONDS: i64 = 30;
/// Minimum `init_courier` credit: what the actions of a delegation's free
/// commits cost. A courier is paid for each sending by the account it carries
/// (`fund_courier`), so this is a float, not a budget.
pub const MIN_COURIER_CREDIT: u64 = FREE_COMMITS * ACTION_FEE;
pub const MAX_LEVERAGE: u16 = 1000;
/// The size of a bet scales with the pool (owner's rule): the leveraged total
/// of one position (margin times leverage) is at most this many times the USDC
/// the pool holds when it is opened. With 100 USDC in the pool a position can
/// be 1,000: 10 at 100x, 1 at 1000x, 100 at 10x. There is no fixed maximum bet
/// (`Config.max_margin_usd` is no longer a limit).
pub const POOL_POSITION_MULTIPLE: u64 = 10;

/// Written to `Trader.layout` by this program version ("PAPERAC1"). A trader
/// delegated before settle-at-cash-out holds its old ER claim list in the bytes
/// that are now `usdp_won .. reserved`. Without the mark those bytes mean
/// nothing: `logic::adopt_layout` clears them the first time this version
/// touches the trader, and base ignores the winnings of any committed copy
/// that lacks it (a stale copy from before the upgrade can be applied by
/// anyone at any time).
pub const SETTLE_LAYOUT: u64 = 0x5041_5045_5241_4331;

pub const USDC: u8 = 0;
pub const USDPR: u8 = 1;
/// The USDPR mint: a Token-2022 mint with the scaled-UI-amount extension, owned
/// by the config PDA. Raw amounts are shares; the mint's multiplier is
/// `Config.usdp_index / SCALE`, so every balance shows its USDC worth.
pub const USDPR_MINT: Pubkey = pda(&[b"usdp"], &ID);
pub const USDPR_DECIMALS: u8 = 6;
/// Mint (165 padded) + account type (1) + one extension (4 + 56).
pub const USDPR_MINT_SPACE: usize = 226;
pub const TOKEN_2022: Pubkey = pubkey!("TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb");
/// Metaplex's Token Metadata program: where wallets and explorers read a
/// token's name, symbol and picture.
pub const TOKEN_METADATA: Pubkey = pubkey!("metaqbxxUerdq28cj1RbAWkYQm3ybzjb6a8bt518x1s");
/// The USDPR mint's record there (`["metadata", TOKEN_METADATA, mint]`),
/// created by `name_token`.
pub const USDPR_METADATA: Pubkey =
    pda(&[b"metadata", TOKEN_METADATA.as_array(), USDPR_MINT.as_array()], &TOKEN_METADATA);

pub const SLOT_FREE: u8 = 0;
pub const SLOT_OPEN: u8 = 1;

pub const REASON_STOP: u8 = 1;
pub const REASON_TAKE: u8 = 2;
pub const REASON_LIQUIDATION: u8 = 3;
pub const REASON_MANUAL: u8 = 4;
/// Settled at entry because the admin voided the market (`MARKET_VOID`).
pub const REASON_VOID: u8 = 5;
/// Closed by the tick because the market's price stopped moving (`MARKET_SESSION`).
pub const REASON_STOPPED: u8 = 6;

#[ephemeral]
#[program]
pub mod paperacid {
    use super::*;

    // ----- base (Solana) -----

    pub fn initialize(ctx: Context<Initialize>, params: InitParams) -> Result<()> {
        base::handle_initialize(ctx, params)
    }

    pub fn set_params(ctx: Context<SetParams>, params: ParamsArgs) -> Result<()> {
        base::handle_set_params(ctx, params)
    }

    pub fn init_book(ctx: Context<InitBook>) -> Result<()> {
        base::handle_init_book(ctx)
    }

    pub fn delegate_book(ctx: Context<DelegateBook>) -> Result<()> {
        base::handle_delegate_book(ctx)
    }

    /// Admin: create the shared ledger.
    pub fn init_ledger(ctx: Context<InitLedger>) -> Result<()> {
        base::handle_init_ledger(ctx)
    }

    /// Admin: delegate the shared ledger to the ER validator.
    pub fn delegate_ledger(ctx: Context<DelegateLedger>) -> Result<()> {
        base::handle_delegate_ledger(ctx)
    }

    /// Admin: create the market registry PDA and its delegation buffer at 10,240 bytes each.
    pub fn init_markets(ctx: Context<InitMarkets>) -> Result<()> {
        base::handle_init_markets(ctx)
    }

    /// Admin: grow the registry and its delegation buffer toward full size; the
    /// call that completes the registry writes its discriminator and bump.
    /// Idempotent once both are full.
    pub fn extend_markets(ctx: Context<ExtendMarkets>) -> Result<()> {
        base::handle_extend_markets(ctx)
    }

    /// Admin: delegate the full registry to the ER validator.
    pub fn delegate_markets(ctx: Context<DelegateMarkets>) -> Result<()> {
        base::handle_delegate_markets(ctx)
    }

    pub fn setup_trader(ctx: Context<SetupTrader>, credit_lamports: u64) -> Result<()> {
        base::handle_setup_trader(ctx, credit_lamports)
    }

    pub fn delegate_trader(ctx: Context<DelegateTrader>) -> Result<()> {
        base::handle_delegate_trader(ctx)
    }

    /// USDC only: any other collateral kind is refused.
    pub fn deposit(ctx: Context<Deposit>, collateral: u8, amount: u64) -> Result<()> {
        base::handle_deposit(ctx, collateral, amount)
    }

    /// Permissionless. Target of the post-commit Magic Action.
    pub fn apply(ctx: Context<Apply>) -> Result<()> {
        base::handle_apply(ctx)
    }

    /// Permissionless: creates courier `index`, a small account that can carry
    /// withdrawals to Solana when a trader's own commit is not delivered.
    pub fn init_courier(ctx: Context<InitCourier>, index: u32, credit_lamports: u64) -> Result<()> {
        base::handle_init_courier(ctx, index, credit_lamports)
    }

    /// Permissionless: delegates courier `index` to the ER validator.
    pub fn delegate_courier(ctx: Context<DelegateCourier>, index: u32) -> Result<()> {
        base::handle_delegate_courier(ctx, index)
    }

    /// Permissionless. Target of a courier's post-commit Magic Action: `apply`
    /// from a courier's message instead of the trader's own commit.
    pub fn apply_courier(ctx: Context<ApplyCourier>) -> Result<()> {
        base::handle_apply_courier(ctx)
    }

    /// Closes an undelegated, flat, empty and fully settled Trader and sends
    /// its lamports to the owner; an empty Custody is closed with it. Anyone
    /// may call it after `close_account` (the post-undelegate Magic Action
    /// does); the owner may at any time by signing.
    pub fn close_trader(ctx: Context<CloseTrader>) -> Result<()> {
        base::handle_close_trader(ctx)
    }

    /// Admin, once: creates the USDPR mint and starts its index at one to one.
    pub fn init_usdp(ctx: Context<InitUsdp>) -> Result<()> {
        base::handle_init_usdp(ctx)
    }

    /// Admin, once: gives USDPR its name, its symbol and the address of its
    /// description and picture, as a Metaplex metadata record. Only a mint's
    /// authority can create that record, and USDPR's is the config PDA, so the
    /// program signs for it. The admin pays for the record and is the one who
    /// can change it afterwards (directly with Metaplex, without this program).
    /// Nothing else about the token changes.
    pub fn name_token(ctx: Context<NameToken>, name: String, symbol: String, uri: String) -> Result<()> {
        base::handle_name_token(ctx, name, symbol, uri)
    }

    /// Devnet only: mints test USDC to the caller.
    #[cfg(not(feature = "mainnet"))]
    pub fn faucet(ctx: Context<Faucet>) -> Result<()> {
        base::handle_faucet(ctx)
    }

    pub fn withdraw_reserve(ctx: Context<WithdrawReserve>, bucket: u8, amount: u64) -> Result<()> {
        base::handle_withdraw_reserve(ctx, bucket, amount)
    }

    /// Operator: pays out the operations bucket (1% of every loss), 90% to the
    /// operator and 10% to the save-fee reservoir.
    pub fn claim_operations(ctx: Context<ClaimOperations>) -> Result<()> {
        base::handle_claim_operations(ctx)
    }

    /// Permissionless. Turns the operations bucket into SOL at the SOL price
    /// the last ledger save recorded: 90% to the operator, 10% to the save-fee
    /// reservoir. The post-commit action of a save that is due one; does
    /// nothing (and succeeds) when there is nothing to convert.
    pub fn convert_operations(ctx: Context<ConvertOperations>) -> Result<()> {
        base::handle_convert_operations(ctx)
    }

    /// Permissionless. Moves the reservoir's SOL into the ledger's rollup
    /// balance through MagicBlock's delegated-lamports transfer. Does nothing
    /// (and succeeds) below `FILL_MIN_LAMPORTS`. `salt` must be unused.
    pub fn fill_ledger(ctx: Context<FillLedger>, salt: [u8; 32]) -> Result<()> {
        base::handle_fill_ledger(ctx, salt)
    }

    /// Devnet only. Permissionless. Adds SOL to the reserve `convert_operations`
    /// sells from (devnet stand-in for the exchange).
    #[cfg(not(feature = "mainnet"))]
    pub fn fund_reserve(ctx: Context<FundReserve>, lamports: u64) -> Result<()> {
        base::handle_fund_reserve(ctx, lamports)
    }

    /// Devnet only. Admin: re-seed the SOL->USDC fixture (mint USD in, take SOL out).
    #[cfg(not(feature = "mainnet"))]
    pub fn rebalance_amm(ctx: Context<RebalanceAmm>, add_usd: u64, remove_sol: u64) -> Result<()> {
        base::handle_rebalance_amm(ctx, add_usd, remove_sol)
    }

    // ----- ephemeral rollup -----

    pub fn sync(ctx: Context<SyncTrader>) -> Result<()> {
        er::handle_sync(ctx)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn open(
        ctx: Context<OpenPosition>,
        market: u8,
        long: bool,
        leverage: u16,
        collateral: u8,
        margin: u64,
        stop_bps: u16,
        take_bps: u16,
        limit_price: u64,
    ) -> Result<()> {
        let request = logic::OpenRequest { market, long, leverage, collateral, margin, stop_bps, take_bps, limit_price };
        er::handle_open(ctx, request)
    }

    /// Rollup only: the result waits on the rollup balance until the next settlement.
    /// ER. Turns USDC from the trading balance into USDPR at the pool's
    /// current value: the USDC joins the pool.
    pub fn provide(ctx: Context<PoolAction>, amount: u64) -> Result<()> {
        er::handle_provide(ctx, amount)
    }

    /// ER. Burns `shares` of USDPR from the trading balance. Their worth in
    /// USDC comes back to the USDC balance from the pool, at once when it
    /// holds it and nobody is ahead, otherwise first in, first out.
    pub fn redeem(ctx: Context<PoolAction>, shares: u64) -> Result<()> {
        er::handle_redeem(ctx, shares)
    }

    /// ER, permissionless: anyone with a trading account sells SOL from it to
    /// the Reserve and is paid USDC from the costs the Reserve has set aside, at
    /// the SOL feed's price plus a premium that rises as the Reserve's SOL runs
    /// low. This is what keeps the platform in SOL with nobody running it. It
    /// takes at most what brings the Reserve to its target and what the costs
    /// can pay for; `min_usd` refuses a sale that would pay less.
    pub fn sell_sol(ctx: Context<SwapFee>, lamports: u64, min_usd: u64) -> Result<()> {
        er::handle_sell_sol(ctx, lamports, min_usd)
    }

    /// ER, admin. Moves `shares` of the owner's USDPR (minted by losses and
    /// held in the pool's books, where they earn) to a trading account, from
    /// where they are redeemed or withdrawn like any USDPR.
    pub fn claim_owner(ctx: Context<ClaimOwner>, shares: u64) -> Result<()> {
        er::handle_claim_owner(ctx, shares)
    }

    /// ER. Before a withdrawal: the trader swaps USDC (0) or USDPR (1) for the
    /// SOL that withdrawal's commit costs, from the platform's SOL on the
    /// rollup, at the SOL feed's price plus a margin. Their account's own SOL
    /// then pays the commit and is left where it was. Does nothing (and
    /// succeeds) when the swap cannot be made: no fresh SOL price, no SOL to
    /// spare, not enough of that currency, or a swap already waiting.
    pub fn swap_fee(ctx: Context<SwapFee>, collateral: u8) -> Result<()> {
        er::handle_swap_fee(ctx, collateral)
    }

    /// ER, permissionless. Pays the head of the redemption queue out of the
    /// pool when `trader` is the one at the head.
    pub fn pay_queue(ctx: Context<PayQueue>) -> Result<()> {
        er::handle_pay_queue(ctx)
    }

    pub fn close(ctx: Context<ClosePosition>, slot: u8) -> Result<()> {
        er::handle_close(ctx, slot)
    }

    /// Cash-out: records the withdrawal and commits, settling every unsettled
    /// win and loss on base with it.
    pub fn withdraw(ctx: Context<Withdraw>, collateral: u8, amount: u64) -> Result<()> {
        er::handle_withdraw(ctx, collateral, amount)
    }

    /// Cash-out of the whole rollup balance, USDC and SOL, in one settlement.
    /// A flat trader can always afford it with its last settlement.
    pub fn withdraw_all(ctx: Context<Withdraw>) -> Result<()> {
        er::handle_withdraw_all(ctx)
    }

    /// ER, owner. Pays for the courier that is about to be sent. With
    /// `collateral` USDC (0) or USDPR (1) the trader swaps that currency for
    /// what the courier's commit costs, from the platform's SOL on the rollup
    /// (the fee swap, for a courier); otherwise, or when the swap cannot be
    /// made, the trading account's own SOL pays. Does nothing (and succeeds)
    /// when neither can.
    pub fn fund_courier(ctx: Context<FundCourier>, collateral: u8) -> Result<()> {
        er::handle_fund_courier(ctx, collateral)
    }

    /// ER, owner. A withdrawal Solana has not applied `RELAY_WAIT_SECONDS`
    /// after it was sent goes again by courier. Solana pays once.
    pub fn relay(ctx: Context<Relay>) -> Result<()> {
        er::handle_relay(ctx)
    }

    /// ER, owner. `withdraw`, carried to Solana by a courier instead of the
    /// trader's own commit: for an account whose commits are not delivered.
    pub fn courier_withdraw(ctx: Context<CourierWithdraw>, collateral: u8, amount: u64) -> Result<()> {
        er::handle_courier_withdraw(ctx, collateral, amount)
    }

    /// ER, owner. `withdraw_all` by courier.
    pub fn courier_withdraw_all(ctx: Context<CourierWithdraw>) -> Result<()> {
        er::handle_courier_withdraw_all(ctx)
    }

    /// Owner, flat trader only: cashes out the whole rollup balance, cancels
    /// the crank, then commits and undelegates the trader. `apply` settles it
    /// on base and `close_trader` returns its rent and fee balance.
    pub fn close_account(ctx: Context<CloseAccount>) -> Result<()> {
        er::handle_close_account(ctx)
    }

    /// Owner: note the current price of a SESSION market. An open in that
    /// market within `LIVE_SECONDS` is accepted only at a different price,
    /// which shows the market is trading.
    pub fn watch(ctx: Context<Watch>, market: u8) -> Result<()> {
        er::handle_watch(ctx, market)
    }

    pub fn set_triggers(ctx: Context<SetTriggers>, slot: u8, stop_bps: u16, take_bps: u16) -> Result<()> {
        er::handle_set_triggers(ctx, slot, stop_bps, take_bps)
    }

    /// No signer. Invoked by the trader's Hydra crank or by anyone.
    pub fn tick<'info>(ctx: Context<'info, Tick<'info>>) -> Result<()> {
        er::handle_tick(ctx)
    }

    /// Book admin: list feeds. `remaining_accounts` are the feed accounts in
    /// the order of `markets`.
    pub fn add_markets(ctx: Context<AddMarkets>, markets: Vec<NewMarket>) -> Result<()> {
        er::handle_add_markets(ctx, markets)
    }

    /// Book admin: change a listed market's flags (OPEN, VOID), leverage cap and OI cap.
    pub fn set_market(ctx: Context<SetMarket>, index: u8, flags: u8, max_leverage: u16, oi_cap: u64) -> Result<()> {
        er::handle_set_market(ctx, index, flags, max_leverage, oi_cap)
    }

    /// Owner: replace a missing, stuck or outdated crank with a new generation.
    pub fn restart_crank(ctx: Context<RestartCrank>) -> Result<()> {
        er::handle_restart_crank(ctx)
    }
}
