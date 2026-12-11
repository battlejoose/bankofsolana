//! Ephemeral-rollup instructions: trading, the permissionless crank `tick`,
//! Hydra crank lifecycle, the commits that settle a trader on base (at
//! cash-out and when idle) with the `apply` Magic Action, the commit that
//! undelegates a trader for closing, and the market registry's ER-side
//! administration.
use crate::logic::{self, OpenRequest};
use crate::oracle;
use crate::state::*;
use crate::*;
use anchor_lang::InstructionData;
use ephemeral_rollups_sdk::crank::hydra::{ephemeral as hydra_cpi, CreateArgs};
use ephemeral_rollups_sdk::ephem::{CallHandler, FoldableIntentBuilder, MagicIntentBundleBuilder};
use ephemeral_rollups_sdk::{ActionArgs, ShortAccountMeta};
use hydra_api::instruction::{SchedMeta, ScheduledIx};

const TOKEN_PROGRAM: Pubkey = anchor_spl::token::ID;

/// SOL collateral price from the SOL market's registry entry, if fresh.
fn sol_price(markets: &Markets, sol_feed: &AccountInfo, clock: &Clock) -> Option<u64> {
    let entry = markets.listed(SOL_MARKET)?;
    oracle::read_feed(sol_feed, entry, clock.unix_timestamp, clock.slot).ok().map(|q| q.price)
}

fn custody_address(owner: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"custody2", owner.as_ref()], &crate::ID).0
}

/// The owner's associated USDPR token account (Token-2022).
fn usdp_account(owner: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(
        &[owner.as_ref(), TOKEN_2022.as_ref(), USDPR_MINT.as_ref()],
        &anchor_spl::associated_token::ID,
    )
    .0
}

/// `apply` metas in `base::Apply` order.
pub fn apply_metas(trader: &Pubkey, owner: &Pubkey, owner_usdc: &Pubkey, custody: &Pubkey) -> Vec<ShortAccountMeta> {
    [
        (CONFIG_ADDRESS, true),
        (*custody, true),
        (*trader, false),
        (USDC_VAULT_ADDRESS, true),
        (*owner_usdc, true),
        (USDPR_MINT, true),
        (usdp_account(owner), true),
        (TOKEN_PROGRAM, false),
        (TOKEN_2022, false),
    ]
    .into_iter()
    .map(|(pubkey, is_writable)| ShortAccountMeta { pubkey, is_writable })
    .collect()
}

/// `convert_operations` metas in `base::ConvertOperations` order.
pub fn convert_metas() -> Vec<ShortAccountMeta> {
    [
        (CONFIG_ADDRESS, true),
        (LEDGER_ADDRESS, false),
        (SOL_VAULT_ADDRESS, true),
        (OPERATOR, true),
        (RESERVOIR_ADDRESS, true),
        (USDPR_MINT, true),
        (TOKEN_2022, false),
    ]
        .into_iter()
        .map(|(pubkey, is_writable)| ShortAccountMeta { pubkey, is_writable })
        .collect()
}

/// The shared ledger among a tick's trailing accounts (a crank created before
/// the ledger existed carries none).
fn ledger_info<'a, 'info>(remaining: &'a [AccountInfo<'info>]) -> Option<&'a AccountInfo<'info>> {
    remaining.iter().find(|info| info.key == &LEDGER_ADDRESS && info.is_writable && info.owner == &crate::ID)
}

/// Runs `f` on the ledger held in `info`.
fn with_ledger<R>(info: &AccountInfo, f: impl FnOnce(&mut Ledger) -> R) -> Result<R> {
    let mut data = info.try_borrow_mut_data()?;
    let size = 8 + std::mem::size_of::<Ledger>();
    require!(data.len() >= size && data[..8] == *Ledger::DISCRIMINATOR, Fault::State);
    let ledger: &mut Ledger = bytemuck::try_from_bytes_mut(&mut data[8..size]).map_err(|_| Fault::State)?;
    Ok(f(ledger))
}

/// Records a result in the ledger: `before` is the trader's (won, lost) before it.
/// Records a change in the ledger's backup of the owner's balances. `before`
/// is the trader's USDPR lost before it: a loss counts towards the next save.
fn record_result(ledger: &AccountInfo, trader: &Trader, before: u64, now: i64) -> Result<()> {
    let lost = trader.usdp_lost.saturating_sub(before);
    with_ledger(ledger, |l| {
        // 1% of every loss is the operations share (an estimate for display).
        l.ops_usd = l.ops_usd.saturating_add(lost / 100);
        logic::ledger_record(l, trader, lost, now)
    })?;
    Ok(())
}

/// A save: commits the ledger (the pool's books and the backup of every
/// owner's balances), paid from its own lamports, with one action on Solana,
/// `convert_operations`, which brings the pool's totals over. Returns false
/// (and does nothing) when the ledger cannot pay for it.
fn save_ledger<'info>(
    ledger: &AccountInfo<'info>,
    magic: &MagicAccounts<'_, 'info>,
    now: i64,
    sol_price: Option<u64>,
) -> Result<bool> {
    let rent = Rent::get()?.minimum_balance(ledger.data_len());
    if ledger.lamports() < rent + LIVE_COMMIT_FEE + CONVERT_ACTION_FEE {
        return Ok(false);
    }
    let bump = with_ledger(ledger, |l| {
        logic::ledger_save(l, now, sol_price);
        [l.bump]
    })?;
    let actions = vec![CallHandler {
        destination_program: crate::ID,
        accounts: convert_metas(),
        args: ActionArgs::new(crate::instruction::ConvertOperations {}.data()),
        escrow_authority: ledger.clone(),
        compute_units: CONVERT_ACTION_CU,
    }];
    let seeds: [&[u8]; 2] = [b"ledger2", &bump];
    MagicIntentBundleBuilder::new(ledger.clone(), magic.magic_context.clone(), magic.magic_program.clone())
        .magic_fee_vault(magic.magic_fee_vault.clone())
        .commit(&[ledger.clone()])
        .add_post_commit_actions(actions)
        .build_and_invoke_signed(&[&seeds[..]])?;
    Ok(true)
}

/// `close_trader` metas in `base::CloseTrader` order.
pub fn close_trader_metas(trader: &Pubkey, owner: &Pubkey, custody: &Pubkey) -> Vec<ShortAccountMeta> {
    [(CONFIG_ADDRESS, false), (*custody, true), (*trader, true), (*owner, true)]
        .into_iter()
        .map(|(pubkey, is_writable)| ShortAccountMeta { pubkey, is_writable })
        .collect()
}

/// The fixed head of every crank template, in exactly the `Tick` account order.
pub fn tick_fixed_accounts(trader: &Pubkey, custody: &Pubkey, crank: &Pubkey) -> [(Pubkey, bool); TICK_FIXED_ACCOUNTS] {
    [
        (*trader, true),
        (BOOK_ADDRESS, true),
        (*custody, false),
        (MARKETS_ADDRESS, true),
        (SOL_FEED, false),
        (INSTRUCTIONS_SYSVAR, false),
        (MAGIC_CONTEXT, true),
        (MAGIC_PROGRAM, false),
        (MAGIC_FEE_VAULT, true),
        (*crank, true),
        (EPHEMERAL_VAULT, true),
        (HYDRA_ER, false),
    ]
}

/// Crank template: the fixed `Tick` accounts, then the covered feeds
/// (read-only remaining accounts; `logic::covered_feeds` already dropped the
/// SOL feed and duplicates). No signer flags. At most `MAX_SCHEDULED_ACCOUNTS`.
pub fn tick_template(trader: &Pubkey, custody: &Pubkey, crank: &Pubkey, feeds: &[Pubkey]) -> Result<Vec<(Pubkey, bool)>> {
    let mut template = tick_fixed_accounts(trader, custody, crank).to_vec();
    for feed in feeds {
        require!(!template.iter().any(|(key, _)| key == feed), Fault::Binding);
        template.push((*feed, false));
    }
    // Last: the shared ledger, so a tick that closes a slot can record it and save.
    template.push((LEDGER_ADDRESS, true));
    require!(template.len() <= MAX_SCHEDULED_ACCOUNTS, Fault::State);
    Ok(template)
}

pub fn crank_address(trader: &Pubkey, seed: &[u8; 32]) -> Pubkey {
    Pubkey::find_program_address(&[b"crank", trader.as_ref(), seed], &HYDRA_ER).0
}

fn trader_seeds<'a>(owner: &'a Pubkey, bump: &'a [u8; 1]) -> [&'a [u8]; 3] {
    [b"trader2", owner.as_ref(), bump]
}

/// True when the trader PDA holds rent plus what its next `settlements`
/// commits cost (`logic::settle_cost`).
fn has_settle_budget(trader: &Account<Trader>, settlements: u64) -> Result<bool> {
    let info = trader.to_account_info();
    let rent = Rent::get()?.minimum_balance(info.data_len());
    Ok(info.lamports() >= logic::settle_lamports_needed(trader, rent, settlements))
}

/// A Hydra crank that still exists on the ER.
fn crank_alive(crank: &AccountInfo) -> bool {
    crank.owner == &HYDRA_ER && crank.data_len() > 0
}

/// Accounts a commit needs besides the trader.
pub struct MagicAccounts<'a, 'info> {
    pub magic_context: &'a AccountInfo<'info>,
    pub magic_program: &'a AccountInfo<'info>,
    pub magic_fee_vault: &'a AccountInfo<'info>,
}

/// The `apply` Base Action that settles the trader's commit on base.
fn apply_action<'info>(trader: &Account<'info, Trader>, custody: &Pubkey) -> CallHandler<'info> {
    let info = trader.to_account_info();
    CallHandler {
        destination_program: crate::ID,
        accounts: apply_metas(&info.key(), &trader.owner, &trader.owner_usdc, custody),
        args: ActionArgs::new(crate::instruction::Apply {}.data()),
        escrow_authority: info,
        compute_units: ACTION_CU,
    }
}

/// Commits the trader with the `apply` post-commit action: the settlement.
/// Returns false (and does nothing) unless the trader PDA can pay
/// `settlements` at the worst-case price: this commit and the ones the caller
/// must leave affordable (`logic::tick_settlements`,
/// `logic::withdraw_settlements`; see the fee budget in `logic`).
fn commit_trader<'info>(
    trader: &mut Account<'info, Trader>,
    magic: &MagicAccounts<'_, 'info>,
    now: i64,
    settlements: u64,
) -> Result<bool> {
    let info = trader.to_account_info();
    if !has_settle_budget(trader, settlements)? {
        return Ok(false);
    }
    logic::mark_committed(trader, now);
    trader.exit(&crate::ID)?;

    let (owner, bump) = (trader.owner, [trader.bump]);
    let action = apply_action(trader, &custody_address(&owner));
    let seeds = trader_seeds(&owner, &bump);
    MagicIntentBundleBuilder::new(info.clone(), magic.magic_context.clone(), magic.magic_program.clone())
        .magic_fee_vault(magic.magic_fee_vault.clone())
        .commit(&[info])
        .add_post_commit_actions([action])
        .build_and_invoke_signed(&[&seeds[..]])?;
    emit!(Committed { trader: trader.key(), fingerprint: trader.committed_fingerprint });
    Ok(true)
}

/// Commits and undelegates a trader marked for closing. On base `apply`
/// settles the commit, and once the trader is undelegated `close_trader`
/// returns its lamports to the owner. Nothing may write the trader after this
/// call: the rollup has already handed it to the delegation program.
fn commit_and_close_trader<'info>(
    trader: &mut Account<'info, Trader>,
    custody: &Pubkey,
    magic: &MagicAccounts<'_, 'info>,
    now: i64,
) -> Result<()> {
    let info = trader.to_account_info();
    logic::mark_committed(trader, now);
    trader.exit(&crate::ID)?;

    let (owner, bump) = (trader.owner, [trader.bump]);
    let settle = apply_action(trader, custody);
    let close = CallHandler {
        destination_program: crate::ID,
        accounts: close_trader_metas(&info.key(), &owner, custody),
        args: ActionArgs::new(crate::instruction::CloseTrader {}.data()),
        escrow_authority: info.clone(),
        compute_units: CLOSE_ACTION_CU,
    };
    let seeds = trader_seeds(&owner, &bump);
    MagicIntentBundleBuilder::new(info.clone(), magic.magic_context.clone(), magic.magic_program.clone())
        .magic_fee_vault(magic.magic_fee_vault.clone())
        .commit_and_undelegate(&[info])
        .add_post_commit_actions([settle])
        .add_post_undelegate_actions([close])
        .build_and_invoke_signed(&[&seeds[..]])?;
    emit!(Committed { trader: trader.key(), fingerprint: trader.committed_fingerprint });
    Ok(())
}

// ----- sync -----

#[derive(Accounts)]
pub struct SyncTrader<'info> {
    #[account(mut, seeds = [b"trader2", trader.owner.as_ref()], bump = trader.bump)]
    pub trader: Box<Account<'info, Trader>>,
    #[account(seeds = [b"custody2", trader.owner.as_ref()], bump = custody.bump)]
    pub custody: Box<Account<'info, Custody>>,
    /// CHECK: The shared ledger (the pool); address, owner and layout are checked.
    #[account(mut, address = LEDGER_ADDRESS, owner = crate::ID)]
    pub ledger: UncheckedAccount<'info>,
}

/// Brings the trader's dividend record up to the pool's index, credits new
/// deposits and turns deposited USDC into USDPR (`logic::sync_and_flip`).
fn sync_and_flip<'info>(trader: &mut Account<'info, Trader>, custody: &Custody, ledger: &AccountInfo<'info>) -> Result<()> {
    with_ledger(ledger, |pool| logic::sync_and_flip(pool, trader, custody))??;
    Ok(())
}

/// Permissionless: credits a trader's new deposits, as USDPR.
pub fn handle_sync(ctx: Context<SyncTrader>) -> Result<()> {
    let a = ctx.accounts;
    sync_and_flip(&mut a.trader, &a.custody, &a.ledger.to_account_info())
}

// ----- open -----

#[derive(Accounts)]
pub struct OpenPosition<'info> {
    pub owner: Signer<'info>,
    #[account(mut, seeds = [b"trader2", owner.key().as_ref()], bump = trader.bump, has_one = owner)]
    pub trader: Box<Account<'info, Trader>>,
    #[account(mut, address = BOOK_ADDRESS)]
    pub book: AccountLoader<'info, Book>,
    #[account(seeds = [b"custody2", owner.key().as_ref()], bump = custody.bump)]
    pub custody: Box<Account<'info, Custody>>,
    #[account(address = CONFIG_ADDRESS)]
    pub config: Box<Account<'info, Config>>,
    #[account(mut, address = MARKETS_ADDRESS)]
    pub markets: AccountLoader<'info, Markets>,
    /// CHECK: The shared ledger (the pool); address, owner and layout are checked.
    #[account(mut, address = LEDGER_ADDRESS, owner = crate::ID)]
    pub ledger: UncheckedAccount<'info>,
    /// CHECK: Feed of the requested market; `oracle::read_feed` checks it
    /// against the registry entry.
    pub oracle: UncheckedAccount<'info>,
    /// CHECK: Canonical SOL feed; validated against registry entry 2 on read.
    #[account(address = SOL_FEED)]
    pub sol_oracle: UncheckedAccount<'info>,
    /// CHECK: The next-generation crank PDA when this open creates or replaces
    /// the crank (derived and checked in `create_crank`), otherwise `trader.crank`.
    #[account(mut)]
    pub crank: UncheckedAccount<'info>,
    /// CHECK: The current crank, cancelled when this open replaces it.
    /// Read-only in the IDL: the client marks it writable only while it still
    /// exists (the ER rejects a writable account that is neither delegated nor
    /// ephemeral); `cancel_crank` enforces this.
    #[account(address = trader.crank @ Fault::Binding)]
    pub old_crank: UncheckedAccount<'info>,
    /// CHECK: MagicBlock ephemeral vault.
    #[account(mut, address = EPHEMERAL_VAULT)]
    pub vault: UncheckedAccount<'info>,
    /// CHECK: Native MagicBlock program.
    #[account(address = MAGIC_PROGRAM)]
    pub magic_program: UncheckedAccount<'info>,
    /// CHECK: Hydra ephemeral program, present so the CPI can resolve it.
    #[account(address = HYDRA_ER, executable)]
    pub hydra_program: UncheckedAccount<'info>,
}

pub fn handle_open(ctx: Context<OpenPosition>, request: OpenRequest) -> Result<()> {
    let a = ctx.accounts;
    let clock = Clock::get()?;
    // Positions are taken with USDPR only (owner's rule); anything else is
    // refused before a feed is read.
    require!(request.collateral == USDPR, Fault::Collateral);
    sync_and_flip(&mut a.trader, &a.custody, &a.ledger.to_account_info())?;

    // Decided before the slot fills: does this open need a new crank generation?
    let change_crank = logic::crank_change_needed(&a.trader, request.market);
    let feeds = {
        let mut markets = a.markets.load_mut()?;
        let entry = logic::tradable_market(&markets, request.market)?;
        let quote = oracle::read_feed(&a.oracle, &entry, clock.unix_timestamp, clock.slot)?;
        let limits = logic::Limits::from(&**a.config);
        let index = with_ledger(&a.ledger.to_account_info(), |pool| {
            logic::open_position(&mut a.trader, &mut markets, &limits, &request, quote, pool, clock.unix_timestamp)
        })??;

        let slot = a.trader.slots[index];
        logic::count_volume(&mut *a.book.load_mut()?, slot.entry_usd, slot.leverage);
        emit!(TradeOpened {
            owner: a.owner.key(),
            slot: index as u8,
            market: slot.market,
            lazer_id: entry.lazer_id,
            long: slot.long,
            collateral: slot.collateral,
            leverage: slot.leverage,
            margin: slot.margin,
            margin_usd: slot.entry_usd,
            entry: slot.entry,
            nonce: slot.nonce,
        });
        if change_crank {
            logic::covered_feeds(&a.trader, &markets)
        } else {
            Vec::new()
        }
    };

    if change_crank {
        let vault = a.vault.to_account_info();
        let magic_program = a.magic_program.to_account_info();
        if a.trader.crank_active {
            let old = HydraAccounts { crank: &a.old_crank.to_account_info(), vault: &vault, magic_program: &magic_program };
            cancel_crank(&mut a.trader, &old)?;
        }
        let new = HydraAccounts { crank: &a.crank.to_account_info(), vault: &vault, magic_program: &magic_program };
        create_crank(&mut a.trader, &a.custody.key(), &feeds, &new, clock.slot)?;
    }

    // A position needs no commit of its own (its result is final here). The
    // account must only stay rent-exempt after the crank's rent.
    require!(has_settle_budget(&a.trader, 0)?, Fault::Funds);
    Ok(())
}

/// Hydra accounts for crank create / cancel.
struct HydraAccounts<'a, 'info> {
    crank: &'a AccountInfo<'info>,
    vault: &'a AccountInfo<'info>,
    magic_program: &'a AccountInfo<'info>,
}

fn create_crank<'info>(
    trader: &mut Account<'info, Trader>,
    custody: &Pubkey,
    feeds: &[Pubkey],
    hydra: &HydraAccounts<'_, 'info>,
    slot: u64,
) -> Result<()> {
    let trader_key = trader.key();
    let seed = logic::crank_seed(&trader_key, trader.crank_generation);
    let crank = crank_address(&trader_key, &seed);
    require_keys_eq!(hydra.crank.key(), crank, Fault::Binding);

    let template = tick_template(&trader_key, custody, &crank, feeds)?;
    let metas: Vec<SchedMeta> = template
        .iter()
        .map(|(key, writable)| SchedMeta { pubkey: key.to_bytes(), is_writable: *writable })
        .collect();
    let data = crate::instruction::Tick {}.data();
    let scheduled = [ScheduledIx { program_id: crate::ID.to_bytes(), metas: &metas, data: &data }];
    let args = CreateArgs {
        seed,
        authority: trader_key.to_bytes(),
        start_slot: slot + 1,
        interval_slots: CRANK_INTERVAL_SLOTS,
        remaining: 0,
        priority_tip: 0,
        cu_limit: CRANK_CU_LIMIT,
        scheduled: &scheduled,
    };

    let (owner, bump) = (trader.owner, [trader.bump]);
    let seeds = trader_seeds(&owner, &bump);
    hydra_cpi::create(&trader.to_account_info(), hydra.crank, hydra.vault, hydra.magic_program, &args, &[&seeds[..]])?;

    trader.crank = crank;
    trader.crank_active = true;
    // Marks the crank as built by this version (see `CRANK_TEMPLATE_V2`).
    trader.crank_generation = logic::next_crank_generation(trader.crank_generation);
    emit!(CrankChanged { trader: trader_key, crank, generation: trader.crank_generation, active: true });
    Ok(())
}

// ----- the pool: provide, redeem, pay_queue -----

#[derive(Accounts)]
pub struct PoolAction<'info> {
    pub owner: Signer<'info>,
    #[account(mut, seeds = [b"trader2", owner.key().as_ref()], bump = trader.bump, has_one = owner)]
    pub trader: Box<Account<'info, Trader>>,
    #[account(seeds = [b"custody2", owner.key().as_ref()], bump = custody.bump)]
    pub custody: Box<Account<'info, Custody>>,
    /// CHECK: The shared ledger (the pool); address, owner and layout are checked.
    #[account(mut, address = LEDGER_ADDRESS, owner = crate::ID)]
    pub ledger: UncheckedAccount<'info>,
}

/// USDC from the trading balance joins the pool; the same value of USDPR is
/// minted at the pool's current index.
pub fn handle_provide(ctx: Context<PoolAction>, amount: u64) -> Result<()> {
    let a = ctx.accounts;
    let now = Clock::get()?.unix_timestamp;
    sync_and_flip(&mut a.trader, &a.custody, &a.ledger.to_account_info())?;
    let (shares, index) = with_ledger(&a.ledger.to_account_info(), |pool| {
        let shares = logic::pool_provide(pool, &mut a.trader, amount)?;
        logic::ledger_record(pool, &a.trader, 0, now);
        Ok::<_, Error>((shares, pool.usdp_index))
    })??;
    emit!(Provided { owner: a.owner.key(), usdc: amount, shares, usdp_index: index as u128 });
    Ok(())
}

/// Burns USDPR from the trading balance. Its worth in USDC comes back to the
/// USDC balance from the pool, at once or through the queue.
pub fn handle_redeem(ctx: Context<PoolAction>, shares: u64) -> Result<()> {
    let a = ctx.accounts;
    let now = Clock::get()?.unix_timestamp;
    sync_and_flip(&mut a.trader, &a.custody, &a.ledger.to_account_info())?;
    // `u64::MAX`: every share the trader holds (what a fee swap left of them).
    let shares = if shares == u64::MAX { a.trader.usdp_available } else { shares };
    let (usdc, paid, index) = with_ledger(&a.ledger.to_account_info(), |pool| {
        let (usdc, paid) = logic::pool_redeem(pool, &mut a.trader, shares)?;
        logic::ledger_record(pool, &a.trader, 0, now);
        Ok::<_, Error>((usdc, paid, pool.usdp_index))
    })??;
    emit!(Redeemed { owner: a.owner.key(), shares, usdc, paid, usdp_index: index as u128 });
    Ok(())
}

#[derive(Accounts)]
pub struct PayQueue<'info> {
    #[account(mut, seeds = [b"trader2", trader.owner.as_ref()], bump = trader.bump)]
    pub trader: Box<Account<'info, Trader>>,
    /// CHECK: The shared ledger (the pool); address, owner and layout are checked.
    #[account(mut, address = LEDGER_ADDRESS, owner = crate::ID)]
    pub ledger: UncheckedAccount<'info>,
}

#[derive(Accounts)]
pub struct ClaimOwner<'info> {
    pub admin: Signer<'info>,
    #[account(address = CONFIG_ADDRESS)]
    pub config: Box<Account<'info, Config>>,
    #[account(mut, seeds = [b"trader2", trader.owner.as_ref()], bump = trader.bump)]
    pub trader: Box<Account<'info, Trader>>,
    /// CHECK: The shared ledger (the pool); address, owner and layout are checked.
    #[account(mut, address = LEDGER_ADDRESS, owner = crate::ID)]
    pub ledger: UncheckedAccount<'info>,
}

/// The admin moves owner USDPR out of the pool's books into a trading account.
pub fn handle_claim_owner(ctx: Context<ClaimOwner>, shares: u64) -> Result<()> {
    let a = ctx.accounts;
    require_keys_eq!(a.admin.key(), a.config.admin, Fault::Unauthorized);
    let now = Clock::get()?.unix_timestamp;
    let index = with_ledger(&a.ledger.to_account_info(), |pool| {
        logic::pool_claim_owner(pool, &mut a.trader, shares)?;
        logic::ledger_record(pool, &a.trader, 0, now);
        Ok::<_, Error>(pool.usdp_index)
    })??;
    emit!(OwnerPaid { trader: a.trader.key(), shares, usdp_index: index as u128 });
    Ok(())
}

#[derive(Accounts)]
pub struct SwapFee<'info> {
    pub owner: Signer<'info>,
    #[account(mut, seeds = [b"trader2", owner.key().as_ref()], bump = trader.bump, has_one = owner)]
    pub trader: Box<Account<'info, Trader>>,
    #[account(seeds = [b"custody2", owner.key().as_ref()], bump = custody.bump)]
    pub custody: Box<Account<'info, Custody>>,
    #[account(address = MARKETS_ADDRESS)]
    pub markets: AccountLoader<'info, Markets>,
    /// CHECK: Canonical SOL feed; validated against registry entry 2 on read.
    #[account(address = SOL_FEED)]
    pub sol_oracle: UncheckedAccount<'info>,
    /// CHECK: The shared ledger: the pool's books, and the platform's SOL on
    /// the rollup; address, owner and layout are checked.
    #[account(mut, address = LEDGER_ADDRESS, owner = crate::ID)]
    pub ledger: UncheckedAccount<'info>,
}

/// The trader buys the SOL their next commit costs with USDC or USDPR, so the
/// SOL their account was set up with is not used up by withdrawals. The
/// ledger account sells it (it keeps what its own next save needs), paid in
/// the same instruction at the feed price plus a margin. The lamports move
/// here, in an instruction that makes no inner call, and the withdrawal that
/// follows spends them. One swap per commit; anything missing makes this a
/// no-op, and the withdrawal then runs on the account's own SOL.
pub fn handle_swap_fee(ctx: Context<SwapFee>, collateral: u8) -> Result<()> {
    let a = ctx.accounts;
    let clock = Clock::get()?;
    sync_and_flip(&mut a.trader, &a.custody, &a.ledger.to_account_info())?;
    if a.trader.fee_prepaid > 0 {
        return Ok(());
    }
    let Some(price) = sol_price(&*a.markets.load()?, &a.sol_oracle.to_account_info(), &clock) else {
        return Ok(());
    };
    let ledger = a.ledger.to_account_info();
    let lamports = logic::settle_cost(&a.trader, 1);
    let keep = Rent::get()?.minimum_balance(ledger.data_len()) + LIVE_COMMIT_FEE + CONVERT_ACTION_FEE;
    if ledger.lamports() < keep.saturating_add(lamports) {
        return Ok(());
    }
    let usd = logic::fee_swap_price(lamports, price)?;
    let Some(paid) = with_ledger(&ledger, |pool| logic::pool_fee_swap(pool, &mut a.trader, collateral, usd))?? else {
        return Ok(());
    };
    a.trader.fee_prepaid = lamports;
    let trader = a.trader.to_account_info();
    let (left, more) = (ledger.lamports() - lamports, trader.lamports().checked_add(lamports).ok_or(Fault::Arithmetic)?);
    **ledger.try_borrow_mut_lamports()? = left;
    **trader.try_borrow_mut_lamports()? = more;
    emit!(FeeSwapped { owner: a.owner.key(), collateral, paid, usd, lamports });
    Ok(())
}

/// The other direction of `swap_fee`, open to anyone with a trading account:
/// the owner sells SOL from the account to the Reserve (`logic::pool_buy_sol`).
/// The SOL lands where it is spent, in the ledger's rollup balance, and the
/// USDC is the seller's to withdraw. The seller keeps their account's rent,
/// any fee they prepaid and the price of their own next commit. The lamports
/// move here, in an instruction that makes no inner call.
pub fn handle_sell_sol(ctx: Context<SwapFee>, lamports: u64, min_usd: u64) -> Result<()> {
    let a = ctx.accounts;
    let clock = Clock::get()?;
    sync_and_flip(&mut a.trader, &a.custody, &a.ledger.to_account_info())?;
    let price = sol_price(&*a.markets.load()?, &a.sol_oracle.to_account_info(), &clock).ok_or(Fault::Oracle)?;
    let (ledger, trader) = (a.ledger.to_account_info(), a.trader.to_account_info());
    let rent = Rent::get()?;
    let own = trader
        .lamports()
        .saturating_sub(rent.minimum_balance(trader.data_len()))
        .saturating_sub(a.trader.fee_prepaid)
        .saturating_sub(logic::settle_cost(&a.trader, 1));
    require!(lamports > 0 && lamports <= own, Fault::Funds);
    let spare = ledger.lamports().saturating_sub(rent.minimum_balance(ledger.data_len()));
    let bought = with_ledger(&ledger, |pool| {
        let bought = logic::pool_buy_sol(pool, &mut a.trader, lamports, spare, price)?;
        logic::ledger_record(pool, &a.trader, 0, clock.unix_timestamp);
        Ok::<_, Error>(bought)
    })??;
    require!(bought.usd >= min_usd, Fault::Slippage);
    let (left, more) = (trader.lamports() - bought.lamports, ledger.lamports().checked_add(bought.lamports).ok_or(Fault::Arithmetic)?);
    **trader.try_borrow_mut_lamports()? = left;
    **ledger.try_borrow_mut_lamports()? = more;
    emit!(SolSold { owner: a.owner.key(), lamports: bought.lamports, usd: bought.usd, price, percent: bought.percent });
    Ok(())
}

/// Permissionless: anyone may move the queue on by naming the trader at its
/// head. Pays nothing (and succeeds) when that trader is not at the head or
/// the pool is empty.
pub fn handle_pay_queue(ctx: Context<PayQueue>) -> Result<()> {
    let a = ctx.accounts;
    let now = Clock::get()?.unix_timestamp;
    let paid = with_ledger(&a.ledger.to_account_info(), |pool| {
        let paid = logic::pool_pay_queue(pool, &mut a.trader)?;
        logic::ledger_record(pool, &a.trader, 0, now);
        Ok::<_, Error>(paid)
    })??;
    emit!(ClaimPaid { owner: a.trader.owner, amount: paid, paid_out: paid, queue_head: 0 });
    Ok(())
}

// ----- close -----

#[derive(Accounts)]
pub struct ClosePosition<'info> {
    pub owner: Signer<'info>,
    #[account(mut, seeds = [b"trader2", owner.key().as_ref()], bump = trader.bump, has_one = owner)]
    pub trader: Box<Account<'info, Trader>>,
    #[account(mut, address = BOOK_ADDRESS)]
    pub book: AccountLoader<'info, Book>,
    #[account(mut, address = MARKETS_ADDRESS)]
    pub markets: AccountLoader<'info, Markets>,
    /// CHECK: Feed of the slot's market; `oracle::read_feed` checks it
    /// against the registry entry.
    pub oracle: UncheckedAccount<'info>,
    /// CHECK: Canonical SOL feed; validated against registry entry 2 on read.
    #[account(address = SOL_FEED)]
    pub sol_oracle: UncheckedAccount<'info>,
    /// CHECK: The shared ledger; address, owner and layout are checked.
    #[account(mut, address = LEDGER_ADDRESS, owner = crate::ID)]
    pub ledger: UncheckedAccount<'info>,
}

/// Closes a slot. The result is final here, on the rollup: the payout is in
/// the trader's USDPR and the pool has taken its part.
pub fn handle_close(ctx: Context<ClosePosition>, slot_index: u8) -> Result<()> {
    let a = ctx.accounts;
    let clock = Clock::get()?;
    let now = clock.unix_timestamp;
    let index = slot_index as usize;
    let slot = *a.trader.slots.get(index).ok_or(Fault::State)?;
    require!(slot.state == SLOT_OPEN, Fault::State);

    let before = a.trader.usdp_lost;
    let (price, closed) = {
        let mut markets = a.markets.load_mut()?;
        // Exits work for any listed market, OPEN or not.
        let entry = logic::listed_market(&markets, slot.market)?;
        let (price, reason) = if entry.void() {
            // The admin voided this market (its feed stopped): settle at entry
            // without reading the feed.
            (slot.entry, REASON_VOID)
        } else {
            let price = oracle::read_feed(&a.oracle, &entry, now, clock.slot)?.price;
            let reason = if acidpump_er::math::crossed(price, slot.bust, slot.long) {
                REASON_LIQUIDATION
            } else {
                require!(now - slot.opened_at >= HOLD_SECONDS, Fault::Hold);
                REASON_MANUAL
            };
            (price, reason)
        };
        let mut book = a.book.load_mut()?;
        let closed = with_ledger(&a.ledger.to_account_info(), |pool| {
            logic::finalize(&mut a.trader, &mut book, &mut markets, index, price, reason, pool, now)
        })??;
        (price, closed)
    };
    record_result(&a.ledger.to_account_info(), &a.trader, before, now)?;
    emit_closed(&a.trader, slot_index, price, &closed);
    Ok(())
}

fn emit_closed(trader: &Trader, slot: u8, exit: u64, closed: &logic::Closed) {
    emit!(TradeClosed {
        owner: trader.owner,
        slot,
        market: closed.record.market,
        lazer_id: closed.lazer_id,
        reason: closed.record.reason,
        exit,
        pnl_usd: closed.record.pnl_usd,
        profit: closed.profit,
        usdc_available: trader.usdc_available,
    });
}

// ----- withdraw -----

#[derive(Accounts)]
pub struct Withdraw<'info> {
    pub owner: Signer<'info>,
    #[account(mut, seeds = [b"trader2", owner.key().as_ref()], bump = trader.bump, has_one = owner)]
    pub trader: Box<Account<'info, Trader>>,
    #[account(seeds = [b"custody2", owner.key().as_ref()], bump = custody.bump)]
    pub custody: Box<Account<'info, Custody>>,
    /// CHECK: Canonical MagicBlock context.
    #[account(mut, address = MAGIC_CONTEXT)]
    pub magic_context: UncheckedAccount<'info>,
    /// CHECK: Native MagicBlock program.
    #[account(address = MAGIC_PROGRAM)]
    pub magic_program: UncheckedAccount<'info>,
    /// CHECK: Validator fee vault.
    #[account(mut, address = MAGIC_FEE_VAULT)]
    pub magic_fee_vault: UncheckedAccount<'info>,
    /// CHECK: The shared ledger: what USDPR is worth (the minimum of a
    /// withdrawal), and the pool a just-credited deposit joins; address, owner
    /// and layout are checked.
    #[account(mut, address = LEDGER_ADDRESS, owner = crate::ID)]
    pub ledger: UncheckedAccount<'info>,
}

/// What one USDPR share is worth, from the ledger (read only).
fn usdp_index(ledger: &AccountInfo) -> Result<u64> {
    let data = ledger.try_borrow_data()?;
    let size = 8 + std::mem::size_of::<Ledger>();
    require!(data.len() >= size && data[..8] == *Ledger::DISCRIMINATOR, Fault::State);
    let ledger: &Ledger = bytemuck::try_from_bytes(&data[8..size]).map_err(|_| Fault::State)?;
    Ok(ledger.usdp_index)
}

pub fn handle_withdraw(ctx: Context<Withdraw>, collateral: u8, amount: u64) -> Result<()> {
    let a = ctx.accounts;
    let now = Clock::get()?.unix_timestamp;
    sync_and_flip(&mut a.trader, &a.custody, &a.ledger.to_account_info())?;
    logic::check_min_withdrawal(&a.trader, collateral, amount, usdp_index(&a.ledger.to_account_info())?)?;
    logic::record_withdrawal(&mut a.trader, collateral, amount)?;

    // The cash-out is the settlement: this commit carries every unsettled win
    // and loss to base with the withdrawal. It must leave affordable what is
    // still to come (a later cash-out of the rest, the settlement of open
    // positions). Refusing rolls the ER state back, so a withdrawal never
    // succeeds on the ER without settling on base.
    let settlements = logic::withdraw_settlements(&a.trader);
    let magic = MagicAccounts {
        magic_context: &a.magic_context.to_account_info(),
        magic_program: &a.magic_program.to_account_info(),
        magic_fee_vault: &a.magic_fee_vault.to_account_info(),
    };
    require!(commit_trader(&mut a.trader, &magic, now, settlements)?, Fault::Funds);
    Ok(())
}

/// `withdraw` for the whole free balance, USDC and SOL, in one settlement: a
/// flat trader down to its last settlement can still empty the account.
pub fn handle_withdraw_all(ctx: Context<Withdraw>) -> Result<()> {
    let a = ctx.accounts;
    let now = Clock::get()?.unix_timestamp;
    sync_and_flip(&mut a.trader, &a.custody, &a.ledger.to_account_info())?;
    logic::record_withdrawal_all(&mut a.trader)?;
    let settlements = logic::withdraw_settlements(&a.trader);
    let magic = MagicAccounts {
        magic_context: &a.magic_context.to_account_info(),
        magic_program: &a.magic_program.to_account_info(),
        magic_fee_vault: &a.magic_fee_vault.to_account_info(),
    };
    require!(commit_trader(&mut a.trader, &magic, now, settlements)?, Fault::Funds);
    Ok(())
}

// ----- couriers: the second road to Solana -----

/// `apply_courier` metas in `base::ApplyCourier` order.
pub fn courier_metas(courier: &Pubkey, owner: &Pubkey, owner_usdc: &Pubkey, custody: &Pubkey) -> Vec<ShortAccountMeta> {
    // The order of `apply`, with the courier where the trader is.
    apply_metas(courier, owner, owner_usdc, custody)
}

/// Loads the courier with the trader's withdrawal totals and commits it with
/// the `apply_courier` action. The courier pays MagicBlock from its own
/// lamports (`fund_courier` puts them there); the trader's own commit is not
/// used at all. With a `usdp_index` (what the ledger says a USDPR share is
/// worth now; 0 for none) the same delivery shows it on the mint.
fn send_courier<'info>(
    courier: &mut Account<'info, Courier>,
    trader: &Trader,
    custody: &Account<'info, Custody>,
    magic: &MagicAccounts<'_, 'info>,
    now: i64,
    usdp_index: u64,
) -> Result<()> {
    let info = courier.to_account_info();
    let rent = Rent::get()?.minimum_balance(info.data_len());
    require!(info.lamports() >= rent.saturating_add(logic::courier_cost(courier.sends)), Fault::Funds);
    logic::courier_load(courier, trader, custody, now, usdp_index);
    courier.exit(&crate::ID)?;

    let action = CallHandler {
        destination_program: crate::ID,
        accounts: courier_metas(&info.key(), &trader.owner, &trader.owner_usdc, &custody.key()),
        args: ActionArgs::new(crate::instruction::ApplyCourier {}.data()),
        escrow_authority: info.clone(),
        compute_units: ACTION_CU,
    };
    let (index, bump) = (courier.index.to_le_bytes(), [courier.bump]);
    let seeds: [&[u8]; 3] = [b"courier", &index, &bump];
    MagicIntentBundleBuilder::new(info.clone(), magic.magic_context.clone(), magic.magic_program.clone())
        .magic_fee_vault(magic.magic_fee_vault.clone())
        .commit(&[info.clone()])
        .add_post_commit_actions([action])
        .build_and_invoke_signed(&[&seeds[..]])?;
    emit!(Relayed {
        owner: trader.owner,
        courier: info.key(),
        usdc_withdrawn: trader.usdc_withdrawn,
        usdp_withdrawn: trader.usdp_withdrawn,
    });
    Ok(())
}

/// `SwapFee`'s accounts, then the courier.
#[derive(Accounts)]
pub struct FundCourier<'info> {
    pub owner: Signer<'info>,
    #[account(mut, seeds = [b"trader2", owner.key().as_ref()], bump = trader.bump, has_one = owner)]
    pub trader: Box<Account<'info, Trader>>,
    #[account(seeds = [b"custody2", owner.key().as_ref()], bump = custody.bump)]
    pub custody: Box<Account<'info, Custody>>,
    #[account(address = MARKETS_ADDRESS)]
    pub markets: AccountLoader<'info, Markets>,
    /// CHECK: Canonical SOL feed; validated against registry entry 2 on read.
    #[account(address = SOL_FEED)]
    pub sol_oracle: UncheckedAccount<'info>,
    /// CHECK: The shared ledger: the pool's books, and the platform's SOL on
    /// the rollup; address, owner and layout are checked.
    #[account(mut, address = LEDGER_ADDRESS, owner = crate::ID)]
    pub ledger: UncheckedAccount<'info>,
    #[account(mut, seeds = [b"courier", courier.index.to_le_bytes().as_ref()], bump = courier.bump)]
    pub courier: Box<Account<'info, Courier>>,
}

/// Owner: pays for the courier that is about to be sent, so the courier is
/// left with the balance it had. Goes in front of `relay` or
/// `courier_withdraw`, in an instruction of its own with no inner call.
///
/// With `collateral` USDC (0) or USDPR (1) it is the fee swap, for a courier:
/// the trader pays that currency for what the courier's next commit costs, at
/// the SOL feed's price plus the margin, and the platform's SOL on the rollup
/// (the ledger account) goes straight to the courier. The trading account's
/// own SOL is not touched. When the swap cannot be made (no fresh SOL price,
/// the platform has no SOL to spare, the balance does not cover it, one is
/// already waiting) or with any other `collateral`, the trading account's own
/// SOL pays instead; and when it cannot spare that either, nothing moves and
/// the courier pays from its float.
pub fn handle_fund_courier(ctx: Context<FundCourier>, collateral: u8) -> Result<()> {
    let a = ctx.accounts;
    let clock = Clock::get()?;
    let (trader, courier, ledger) = (a.trader.to_account_info(), a.courier.to_account_info(), a.ledger.to_account_info());
    let cost = logic::courier_cost(a.courier.sends);

    if collateral <= USDPR && a.trader.fee_prepaid == 0 {
        sync_and_flip(&mut a.trader, &a.custody, &ledger)?;
        let price = sol_price(&*a.markets.load()?, &a.sol_oracle.to_account_info(), &clock);
        // The ledger keeps what its own next save needs (as in `swap_fee`).
        let keep = Rent::get()?.minimum_balance(ledger.data_len()) + LIVE_COMMIT_FEE + CONVERT_ACTION_FEE;
        if let (Some(price), true) = (price, ledger.lamports() >= keep.saturating_add(cost)) {
            let usd = logic::fee_swap_price(cost, price)?;
            if let Some(paid) = with_ledger(&ledger, |pool| logic::pool_fee_swap(pool, &mut a.trader, collateral, usd))?? {
                // Paid for: `mark_relayed` clears this when the courier goes.
                a.trader.fee_prepaid = cost;
                let (left, more) = (ledger.lamports() - cost, courier.lamports().checked_add(cost).ok_or(Fault::Arithmetic)?);
                **ledger.try_borrow_mut_lamports()? = left;
                **courier.try_borrow_mut_lamports()? = more;
                emit!(FeeSwapped { owner: a.owner.key(), collateral, paid, usd, lamports: cost });
                return Ok(());
            }
        }
    }

    // No swap: the trading account's own SOL, when it can spare it.
    let rent = Rent::get()?.minimum_balance(trader.data_len());
    if trader.lamports() < rent.saturating_add(cost) {
        return Ok(());
    }
    let (left, more) = (trader.lamports() - cost, courier.lamports().checked_add(cost).ok_or(Fault::Arithmetic)?);
    **trader.try_borrow_mut_lamports()? = left;
    **courier.try_borrow_mut_lamports()? = more;
    Ok(())
}

#[derive(Accounts)]
pub struct Relay<'info> {
    pub owner: Signer<'info>,
    /// CHECK: The owner's Trader, read only: owned by this program, or by the
    /// delegation program once `close_account` has handed it back (a closing
    /// whose commit was never delivered is carried the same way). Decoded in
    /// the handler.
    #[account(
        seeds = [b"trader2", owner.key().as_ref()],
        bump,
        constraint = trader.owner == &crate::ID || trader.owner == &DLP @ Fault::Binding,
    )]
    pub trader: UncheckedAccount<'info>,
    #[account(seeds = [b"custody2", owner.key().as_ref()], bump = custody.bump)]
    pub custody: Box<Account<'info, Custody>>,
    #[account(mut, seeds = [b"courier", courier.index.to_le_bytes().as_ref()], bump = courier.bump)]
    pub courier: Box<Account<'info, Courier>>,
    /// CHECK: Canonical MagicBlock context.
    #[account(mut, address = MAGIC_CONTEXT)]
    pub magic_context: UncheckedAccount<'info>,
    /// CHECK: Native MagicBlock program.
    #[account(address = MAGIC_PROGRAM)]
    pub magic_program: UncheckedAccount<'info>,
    /// CHECK: Validator fee vault.
    #[account(mut, address = MAGIC_FEE_VAULT)]
    pub magic_fee_vault: UncheckedAccount<'info>,
}

#[inline(never)]
fn load_trader(account: &AccountInfo, owner: &Pubkey) -> Result<Box<Trader>> {
    let trader = Box::new(Trader::try_deserialize(&mut &account.try_borrow_data()?[..])?);
    require_keys_eq!(trader.owner, *owner, Fault::Binding);
    Ok(trader)
}

/// Owner: sends a courier with the withdrawals the trading account has
/// recorded and Solana has not applied, once they are late
/// (`logic::check_relay`). Changes nothing on the trader: it is only read.
/// It does not read the ledger either, so this courier carries no index: the
/// mint shows a newer one with the next withdrawal or save.
pub fn handle_relay(ctx: Context<Relay>) -> Result<()> {
    let a = ctx.accounts;
    let now = Clock::get()?.unix_timestamp;
    let trader = load_trader(&a.trader.to_account_info(), &a.owner.key())?;
    logic::check_relay(&trader, &a.custody, now)?;
    let magic = MagicAccounts {
        magic_context: &a.magic_context.to_account_info(),
        magic_program: &a.magic_program.to_account_info(),
        magic_fee_vault: &a.magic_fee_vault.to_account_info(),
    };
    send_courier(&mut a.courier, &trader, &a.custody, &magic, now, 0)
}

/// `Withdraw`'s accounts, then the courier.
#[derive(Accounts)]
pub struct CourierWithdraw<'info> {
    pub owner: Signer<'info>,
    #[account(mut, seeds = [b"trader2", owner.key().as_ref()], bump = trader.bump, has_one = owner)]
    pub trader: Box<Account<'info, Trader>>,
    #[account(seeds = [b"custody2", owner.key().as_ref()], bump = custody.bump)]
    pub custody: Box<Account<'info, Custody>>,
    /// CHECK: Canonical MagicBlock context.
    #[account(mut, address = MAGIC_CONTEXT)]
    pub magic_context: UncheckedAccount<'info>,
    /// CHECK: Native MagicBlock program.
    #[account(address = MAGIC_PROGRAM)]
    pub magic_program: UncheckedAccount<'info>,
    /// CHECK: Validator fee vault.
    #[account(mut, address = MAGIC_FEE_VAULT)]
    pub magic_fee_vault: UncheckedAccount<'info>,
    /// CHECK: The shared ledger, as in `Withdraw`.
    #[account(mut, address = LEDGER_ADDRESS, owner = crate::ID)]
    pub ledger: UncheckedAccount<'info>,
    #[account(mut, seeds = [b"courier", courier.index.to_le_bytes().as_ref()], bump = courier.bump)]
    pub courier: Box<Account<'info, Courier>>,
}

/// Records the trader's withdrawals as sent by courier and sends it. The
/// trader's own commit is never scheduled, so this works for an account whose
/// commits MagicBlock no longer delivers. A courier that cannot be sent is an
/// error, which rolls the withdrawal back: nothing leaves the trading balance
/// without being on its way to Solana.
///
/// The courier also carries what a USDPR share is worth at this moment, and
/// its delivery shows that on the mint before it pays: USDPR arriving in a
/// wallet is shown at what it cost. The withdrawal's own delivery does it,
/// which the trader has paid for (`fund_courier`): no save is involved.
fn withdraw_by_courier(a: &mut CourierWithdraw, now: i64) -> Result<()> {
    let index = usdp_index(&a.ledger.to_account_info())?;
    logic::mark_relayed(&mut a.trader, now);
    let magic = MagicAccounts {
        magic_context: &a.magic_context.to_account_info(),
        magic_program: &a.magic_program.to_account_info(),
        magic_fee_vault: &a.magic_fee_vault.to_account_info(),
    };
    send_courier(&mut a.courier, &a.trader, &a.custody, &magic, now, index)
}

/// `withdraw` by courier: the same withdrawal, carried to Solana by a courier
/// instead of the trader's own commit.
pub fn handle_courier_withdraw(ctx: Context<CourierWithdraw>, collateral: u8, amount: u64) -> Result<()> {
    let a = ctx.accounts;
    let now = Clock::get()?.unix_timestamp;
    sync_and_flip(&mut a.trader, &a.custody, &a.ledger.to_account_info())?;
    logic::check_min_withdrawal(&a.trader, collateral, amount, usdp_index(&a.ledger.to_account_info())?)?;
    logic::record_withdrawal(&mut a.trader, collateral, amount)?;
    withdraw_by_courier(a, now)
}

/// `withdraw_all` by courier.
pub fn handle_courier_withdraw_all(ctx: Context<CourierWithdraw>) -> Result<()> {
    let a = ctx.accounts;
    let now = Clock::get()?.unix_timestamp;
    sync_and_flip(&mut a.trader, &a.custody, &a.ledger.to_account_info())?;
    logic::record_withdrawal_all(&mut a.trader)?;
    withdraw_by_courier(a, now)
}

// ----- close_account -----

/// The first six accounts are those of `Withdraw`, in the same order.
#[derive(Accounts)]
pub struct CloseAccount<'info> {
    pub owner: Signer<'info>,
    #[account(mut, seeds = [b"trader2", owner.key().as_ref()], bump = trader.bump, has_one = owner)]
    pub trader: Box<Account<'info, Trader>>,
    #[account(seeds = [b"custody2", owner.key().as_ref()], bump = custody.bump)]
    pub custody: Box<Account<'info, Custody>>,
    /// CHECK: Canonical MagicBlock context.
    #[account(mut, address = MAGIC_CONTEXT)]
    pub magic_context: UncheckedAccount<'info>,
    /// CHECK: Native MagicBlock program.
    #[account(address = MAGIC_PROGRAM)]
    pub magic_program: UncheckedAccount<'info>,
    /// CHECK: Validator fee vault.
    #[account(mut, address = MAGIC_FEE_VAULT)]
    pub magic_fee_vault: UncheckedAccount<'info>,
    /// CHECK: The trader's crank, cancelled here when it is active. Read-only
    /// in the IDL: the client marks it writable only while the crank is
    /// active and still exists (the ER rejects a writable account that is
    /// neither delegated nor ephemeral); `cancel_crank` enforces this.
    #[account(address = trader.crank @ Fault::Binding)]
    pub crank: UncheckedAccount<'info>,
    /// CHECK: MagicBlock ephemeral vault.
    #[account(mut, address = EPHEMERAL_VAULT)]
    pub vault: UncheckedAccount<'info>,
    /// CHECK: Hydra ephemeral program (for the cancel CPI).
    #[account(address = HYDRA_ER, executable)]
    pub hydra_program: UncheckedAccount<'info>,
    /// CHECK: The shared ledger (the pool): a deposit credited here joins it
    /// and leaves as USDPR with the cash-out; address, owner and layout are
    /// checked.
    #[account(mut, address = LEDGER_ADDRESS, owner = crate::ID)]
    pub ledger: UncheckedAccount<'info>,
}

/// Closes the owner's account from the rollup side: a flat trader is cashed
/// out in full, its crank cancelled (the rent returns to the trader PDA), and
/// the trader committed and undelegated. On base `apply` settles the cash-out
/// and `close_trader` sends the trader's lamports back to the owner.
pub fn handle_close_account(ctx: Context<CloseAccount>) -> Result<()> {
    let a = ctx.accounts;
    let now = Clock::get()?.unix_timestamp;
    // A deposit that arrived and was not touched yet becomes USDPR first, like
    // everywhere else, and leaves with the cash-out.
    sync_and_flip(&mut a.trader, &a.custody, &a.ledger.to_account_info())?;
    logic::record_close(&mut a.trader)?;

    let magic_program = a.magic_program.to_account_info();
    if a.trader.crank_active {
        let hydra = HydraAccounts {
            crank: &a.crank.to_account_info(),
            vault: &a.vault.to_account_info(),
            magic_program: &magic_program,
        };
        cancel_crank(&mut a.trader, &hydra)?;
    }

    // Counted after the crank's rent is back: the commit that undelegates,
    // its `apply` action and the `close_trader` action. Refusing rolls the ER
    // state back, so nothing is cashed out without settling on base.
    let info = a.trader.to_account_info();
    let rent = Rent::get()?.minimum_balance(info.data_len());
    require!(info.lamports() >= logic::close_lamports_needed(&a.trader, rent), Fault::Funds);
    let magic = MagicAccounts {
        magic_context: &a.magic_context.to_account_info(),
        magic_program: &magic_program,
        magic_fee_vault: &a.magic_fee_vault.to_account_info(),
    };
    commit_and_close_trader(&mut a.trader, &a.custody.key(), &magic, now)
}

// ----- watch -----

#[derive(Accounts)]
pub struct Watch<'info> {
    pub owner: Signer<'info>,
    #[account(mut, seeds = [b"trader2", owner.key().as_ref()], bump = trader.bump, has_one = owner)]
    pub trader: Box<Account<'info, Trader>>,
    #[account(address = MARKETS_ADDRESS)]
    pub markets: AccountLoader<'info, Markets>,
    /// CHECK: Feed of the market; `oracle::read_feed` checks it against the
    /// registry entry.
    pub oracle: UncheckedAccount<'info>,
}

pub fn handle_watch(ctx: Context<Watch>, market: u8) -> Result<()> {
    let a = ctx.accounts;
    let clock = Clock::get()?;
    let markets = a.markets.load()?;
    let entry = logic::tradable_market(&markets, market)?;
    let quote = oracle::read_feed(&a.oracle, &entry, clock.unix_timestamp, clock.slot)?;
    logic::adopt_layout(&mut a.trader);
    logic::record_watch(&mut a.trader, market, quote.price, clock.unix_timestamp);
    Ok(())
}

// ----- set_triggers -----

#[derive(Accounts)]
pub struct SetTriggers<'info> {
    pub owner: Signer<'info>,
    #[account(mut, seeds = [b"trader2", owner.key().as_ref()], bump = trader.bump, has_one = owner)]
    pub trader: Box<Account<'info, Trader>>,
}

pub fn handle_set_triggers(ctx: Context<SetTriggers>, slot: u8, stop_bps: u16, take_bps: u16) -> Result<()> {
    logic::set_slot_triggers(&mut ctx.accounts.trader, slot as usize, stop_bps, take_bps)
}

// ----- market registry (ER, Book admin) -----

#[derive(Accounts)]
pub struct AddMarkets<'info> {
    /// Book admin; read-only so it is never debited on the ER.
    pub admin: Signer<'info>,
    #[account(address = BOOK_ADDRESS)]
    pub book: AccountLoader<'info, Book>,
    #[account(mut, address = MARKETS_ADDRESS)]
    pub markets: AccountLoader<'info, Markets>,
}

/// Lists each entry after checking its feed account (same position in
/// `remaining_accounts`): the canonical PDA of its Lazer id, owned by the
/// oracle program, fresh within `LISTING_MAX_AGE`, with `raw >= MIN_TICKS_PER_BUST`.
pub fn handle_add_markets(ctx: Context<AddMarkets>, new_markets: Vec<NewMarket>) -> Result<()> {
    require_keys_eq!(ctx.accounts.book.load()?.admin, ctx.accounts.admin.key(), Fault::Unauthorized);
    let feeds = ctx.remaining_accounts;
    require!(!new_markets.is_empty() && new_markets.len() == feeds.len(), Fault::Params);
    let clock = Clock::get()?;
    let mut markets = ctx.accounts.markets.load_mut()?;
    for (new, account) in new_markets.iter().zip(feeds) {
        require!(new.exponent <= MAX_EXPONENT, Fault::Params);
        let feed = oracle::feed_address(new.lazer_id);
        require_keys_eq!(account.key(), feed, Fault::Binding);
        let candidate = Market { feed, exponent: new.exponent, lazer_id: new.lazer_id, ..Market::default() };
        let quote = oracle::read_feed_within(account, &candidate, clock.unix_timestamp, clock.slot, LISTING_MAX_AGE)?;
        logic::add_market(&mut markets, new, feed, quote.raw)?;
    }
    Ok(())
}

#[derive(Accounts)]
pub struct SetMarket<'info> {
    /// Book admin; read-only so it is never debited on the ER.
    pub admin: Signer<'info>,
    #[account(address = BOOK_ADDRESS)]
    pub book: AccountLoader<'info, Book>,
    #[account(mut, address = MARKETS_ADDRESS)]
    pub markets: AccountLoader<'info, Markets>,
}

pub fn handle_set_market(ctx: Context<SetMarket>, index: u8, flags: u8, max_leverage: u16, oi_cap: u64) -> Result<()> {
    require_keys_eq!(ctx.accounts.book.load()?.admin, ctx.accounts.admin.key(), Fault::Unauthorized);
    logic::set_market(&mut *ctx.accounts.markets.load_mut()?, index, flags, max_leverage, oi_cap)
}

// ----- tick -----

/// No signer accounts: must stay crankable. Order is mirrored by
/// `tick_fixed_accounts`; the covered feeds follow as remaining accounts.
#[derive(Accounts)]
pub struct Tick<'info> {
    #[account(mut, seeds = [b"trader2", trader.owner.as_ref()], bump = trader.bump)]
    pub trader: Box<Account<'info, Trader>>,
    #[account(mut, address = BOOK_ADDRESS)]
    pub book: AccountLoader<'info, Book>,
    #[account(seeds = [b"custody2", trader.owner.as_ref()], bump = custody.bump)]
    pub custody: Box<Account<'info, Custody>>,
    #[account(mut, address = MARKETS_ADDRESS)]
    pub markets: AccountLoader<'info, Markets>,
    /// CHECK: Canonical SOL feed; validated against registry entry 2 on read.
    #[account(address = SOL_FEED)]
    pub sol_feed: UncheckedAccount<'info>,
    /// CHECK: Instructions sysvar.
    #[account(address = INSTRUCTIONS_SYSVAR)]
    pub instructions_sysvar: UncheckedAccount<'info>,
    /// CHECK: Canonical MagicBlock context.
    #[account(mut, address = MAGIC_CONTEXT)]
    pub magic_context: UncheckedAccount<'info>,
    /// CHECK: Native MagicBlock program.
    #[account(address = MAGIC_PROGRAM)]
    pub magic_program: UncheckedAccount<'info>,
    /// CHECK: Validator fee vault.
    #[account(mut, address = MAGIC_FEE_VAULT)]
    pub magic_fee_vault: UncheckedAccount<'info>,
    /// CHECK: Must be this trader's crank.
    #[account(mut, address = trader.crank @ Fault::Binding)]
    pub crank: UncheckedAccount<'info>,
    /// CHECK: MagicBlock ephemeral vault.
    #[account(mut, address = EPHEMERAL_VAULT)]
    pub vault: UncheckedAccount<'info>,
    /// CHECK: Hydra ephemeral program (for the self-cancel CPI).
    #[account(address = HYDRA_ER, executable)]
    pub hydra_program: UncheckedAccount<'info>,
}

/// Lazily read, per-tick price cache. A market's feed is looked up among
/// `sol_feed` and the remaining accounts by the registry entry's key; a
/// missing, stale or invalid feed reads as None.
struct Prices<'a, 'b, 'c> {
    sol_feed: &'a AccountInfo<'b>,
    remaining: &'a [AccountInfo<'c>],
    cache: [(u8, Option<u64>); MAX_SLOTS + 1],
    cached: usize,
    clock: &'a Clock,
}

impl Prices<'_, '_, '_> {
    fn read(&self, entry: &Market) -> Option<u64> {
        let (now, slot) = (self.clock.unix_timestamp, self.clock.slot);
        let quote = if self.sol_feed.key == &entry.feed {
            oracle::read_feed(self.sol_feed, entry, now, slot)
        } else {
            let feed = self.remaining.iter().find(|f| f.key == &entry.feed)?;
            oracle::read_feed(feed, entry, now, slot)
        };
        quote.ok().map(|q| q.price)
    }

    fn get(&mut self, markets: &Markets, market: u8) -> Option<u64> {
        if let Some((_, price)) = self.cache[..self.cached].iter().find(|(m, _)| *m == market) {
            return *price;
        }
        let price = markets.listed(market).and_then(|entry| self.read(entry));
        if self.cached < self.cache.len() {
            self.cache[self.cached] = (market, price);
            self.cached += 1;
        }
        price
    }
}

/// Closes every slot whose liquidation / stop / take triggered, and every slot
/// in a voided market (at its entry). Never exits on stale data: a slot without
/// a fresh price (missing, stale or invalid feed) is skipped until a later
/// tick, except in a SESSION market, where `STOP_SECONDS` without a price
/// closes it at the last one it showed. Returns the number of slots closed.
fn run_triggers(a: &mut Tick, remaining: &[AccountInfo], clock: &Clock, ledger: Option<&AccountInfo>) -> Result<usize> {
    let sol_feed = a.sol_feed.to_account_info();
    let mut prices = Prices { sol_feed: &sol_feed, remaining, cache: [(0, None); MAX_SLOTS + 1], cached: 0, clock };
    let now = clock.unix_timestamp;
    let mut closed_count = 0;
    let mut markets = a.markets.load_mut()?;

    for index in 0..MAX_SLOTS {
        let slot = a.trader.slots[index];
        if slot.state != SLOT_OPEN {
            continue;
        }
        let (price, reason) = if logic::voided(&markets, slot.market) {
            (slot.entry, REASON_VOID)
        } else if let Some(price) = prices.get(&markets, slot.market) {
            let mut reason = logic::trigger_reason(&slot, price, now);
            // A market whose price has stopped is closed to holders too: the
            // position settles at the last price it traded at.
            if reason == 0 && logic::session(&markets, slot.market) && logic::slot_stopped(&mut a.trader, index, price, now) {
                reason = REASON_STOPPED;
            }
            if reason == 0 {
                continue;
            }
            (price, reason)
        } else if logic::session(&markets, slot.market) && logic::slot_silent(&a.trader, index, now) {
            // The feed went silent instead of repeating its price: the market
            // has stopped all the same, and the position settles at the last
            // price it showed rather than riding the gap to the next one.
            (a.trader.slot_price[index], REASON_STOPPED)
        } else {
            continue;
        };
        // A close moves the pool, which is in the ledger: without it nothing closes.
        let Some(pool_info) = ledger else { continue };
        let before = a.trader.usdp_lost;
        let mut book = a.book.load_mut()?;
        let closed = with_ledger(pool_info, |pool| {
            logic::finalize(&mut a.trader, &mut book, &mut markets, index, price, reason, pool, now)
        })??;
        drop(book);
        if let Some(ledger) = ledger {
            record_result(ledger, &a.trader, before, now)?;
        }
        emit_closed(&a.trader, index as u8, price, &closed);
        closed_count += 1;
    }
    Ok(closed_count)
}

pub fn handle_tick<'info>(ctx: Context<'info, Tick<'info>>) -> Result<()> {
    let remaining = ctx.remaining_accounts;
    let a = ctx.accounts;
    let clock = Clock::get()?;
    let now = clock.unix_timestamp;
    let ledger = ledger_info(remaining);
    // A deposit made while a position is open is credited here, as USDPR.
    // Without the ledger no deposit is credited (the pool prices them).
    match ledger {
        Some(ledger) => sync_and_flip(&mut a.trader, &a.custody, ledger)?,
        None => logic::sync_without_deposits(&mut a.trader, &a.custody),
    }
    let closed = run_triggers(a, remaining, &clock, ledger)?;
    // The queue pays this trader when it is at its head.
    if let Some(ledger) = ledger {
        if a.trader.usdc_queued > 0 {
            with_ledger(ledger, |pool| logic::pool_pay_queue(pool, &mut a.trader))??;
        }
    }

    // Results wait on the rollup and in the shared ledger. The tick does not
    // commit the trader; it saves the ledger for everyone once that is due
    // (`logic::ledger_due`), and the save settles the owners on base.
    let (mut uncommitted, mut committed) = (false, false);
    if let Some(ledger) = ledger {
        if with_ledger(ledger, |l| l.dirty_since != 0)? {
            let price = sol_price(&*a.markets.load()?, &a.sol_feed.to_account_info(), &clock);
            let (due, spaced) =
                with_ledger(ledger, |l| (logic::ledger_due(l, price), now - l.saved_at >= COMMIT_MIN_SECONDS))?;
            // Only a save that is due keeps a crank alive; unsaved results below
            // the threshold wait without one.
            uncommitted = due;
            // A tick that closed a position never also asks MagicBlock for a
            // save: if that request failed it would take the liquidation, stop
            // or take profit down with it. The save goes with the next tick
            // that closes nothing (the crank stays alive while one is due).
            if logic::tick_may_save(closed, due, spaced) {
            let magic = MagicAccounts {
                magic_context: &a.magic_context.to_account_info(),
                magic_program: &a.magic_program.to_account_info(),
                magic_fee_vault: &a.magic_fee_vault.to_account_info(),
            };
                committed = save_ledger(ledger, &magic, now, price)?;
            }
        }
    }

    // A crank stays while the ledger holds unsaved results (ticks are free), so
    // there is always one to save it; the cancel never shares a transaction
    // with a close or a save.
    let quiet = logic::tick_may_cancel(closed, committed, uncommitted, logic::open_count(&a.trader));
    if quiet && a.trader.crank_active {
        let hydra = HydraAccounts {
            crank: &a.crank.to_account_info(),
            vault: &a.vault.to_account_info(),
            magic_program: &a.magic_program.to_account_info(),
        };
        cancel_crank(&mut a.trader, &hydra)?;
    }
    Ok(())
}

/// Cancels the trader's crank (refund to the trader) and clears the flag. A
/// crank that no longer exists only clears the flag.
fn cancel_crank<'info>(trader: &mut Account<'info, Trader>, hydra: &HydraAccounts<'_, 'info>) -> Result<()> {
    require_keys_eq!(hydra.crank.key(), trader.crank, Fault::Binding);
    let trader_info = trader.to_account_info();
    if crank_alive(hydra.crank) {
        // The ER rejects writable accounts that are neither delegated nor ephemeral,
        // so callers pass a vanished crank read-only and a live one writable.
        require!(hydra.crank.is_writable, Fault::Binding);
        let (owner, bump) = (trader.owner, [trader.bump]);
        let seeds = trader_seeds(&owner, &bump);
        hydra_cpi::cancel(&trader_info, hydra.crank, &trader_info, hydra.vault, hydra.magic_program, &[&seeds[..]])?;
    }
    trader.crank_active = false;
    emit!(CrankChanged {
        trader: trader_info.key(),
        crank: trader.crank,
        generation: trader.crank_generation,
        active: false,
    });
    Ok(())
}

// ----- restart_crank -----

#[derive(Accounts)]
pub struct RestartCrank<'info> {
    pub owner: Signer<'info>,
    #[account(mut, seeds = [b"trader2", owner.key().as_ref()], bump = trader.bump, has_one = owner)]
    pub trader: Box<Account<'info, Trader>>,
    #[account(seeds = [b"custody2", owner.key().as_ref()], bump = custody.bump)]
    pub custody: Box<Account<'info, Custody>>,
    /// Read for the feeds the new template must cover.
    #[account(address = MARKETS_ADDRESS)]
    pub markets: AccountLoader<'info, Markets>,
    /// CHECK: The current crank (may be gone, stuck or built for an older
    /// program version). Read-only in the IDL: the client marks it writable
    /// only while it still exists (the ER rejects a writable account that is
    /// neither delegated nor ephemeral); `cancel_crank` enforces this.
    #[account(address = trader.crank @ Fault::Binding)]
    pub old_crank: UncheckedAccount<'info>,
    /// CHECK: Hydra crank PDA for the next generation, derived in the handler.
    #[account(mut)]
    pub crank: UncheckedAccount<'info>,
    /// CHECK: MagicBlock ephemeral vault.
    #[account(mut, address = EPHEMERAL_VAULT)]
    pub vault: UncheckedAccount<'info>,
    /// CHECK: Native MagicBlock program.
    #[account(address = MAGIC_PROGRAM)]
    pub magic_program: UncheckedAccount<'info>,
    /// CHECK: Hydra ephemeral program, present so the CPIs can resolve it.
    #[account(address = HYDRA_ER, executable)]
    pub hydra_program: UncheckedAccount<'info>,
}

/// Replaces the crank recorded in `trader.crank` with a fresh generation
/// covering the markets of all open slots. Only for a trader whose flag says
/// a crank is active; otherwise `open` creates one.
pub fn handle_restart_crank(ctx: Context<RestartCrank>) -> Result<()> {
    let a = ctx.accounts;
    require!(a.trader.crank_active, Fault::State);
    let feeds = logic::covered_feeds(&a.trader, &*a.markets.load()?);
    let vault = a.vault.to_account_info();
    let magic_program = a.magic_program.to_account_info();
    let old = HydraAccounts { crank: &a.old_crank.to_account_info(), vault: &vault, magic_program: &magic_program };
    cancel_crank(&mut a.trader, &old)?;

    let new = HydraAccounts { crank: &a.crank.to_account_info(), vault: &vault, magic_program: &magic_program };
    create_crank(&mut a.trader, &a.custody.key(), &feeds, &new, Clock::get()?.slot)?;
    // The account must stay rent-exempt after the new crank's rent.
    require!(has_settle_budget(&a.trader, 0)?, Fault::Funds);
    Ok(())
}
