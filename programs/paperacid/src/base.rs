//! Base-layer instructions: custody, the Magic Action targets (`apply`,
//! `close_trader`), FIFO payouts, staking rewards and the devnet faucet.
use crate::logic;
use crate::state::*;
use crate::*;
use anchor_lang::solana_program::instruction::{AccountMeta, Instruction};
use anchor_lang::solana_program::program::{invoke, invoke_signed};
use anchor_lang::system_program;
use anchor_spl::associated_token::AssociatedToken;
#[cfg(not(feature = "mainnet"))]
use anchor_spl::token::MintTo;
use anchor_spl::token::{self, Mint, Token, TokenAccount, Transfer};
use ephemeral_rollups_sdk::anchor::delegate;
use ephemeral_rollups_sdk::cpi::DelegateConfig;

const CONFIG_SEED: &[u8] = b"config";

fn validate_limits(max_margin_usd: u64, min_entry_usd: u64, max_leverage: u16, faucet_interval: i64) -> Result<()> {
    require!(max_margin_usd > 0 && min_entry_usd <= max_margin_usd, Fault::Params);
    require!(max_leverage >= 1 && max_leverage <= MAX_LEVERAGE, Fault::Params);
    require!(faucet_interval >= 0, Fault::Params);
    Ok(())
}

/// True when `account` is an SPL token account for `mint` owned by `owner`
/// that can receive a transfer now (initialized, not frozen). The owner
/// chooses and controls this account, so a missing, closed, frozen or foreign
/// one must never stop a settlement or the queue: the caller then pays
/// nothing and the amount waits in `Custody.withdraw_due`.
fn usdc_payable(account: &AccountInfo, mint: &Pubkey, owner: &Pubkey) -> bool {
    if account.owner != &token::ID {
        return false;
    }
    let Ok(data) = account.try_borrow_data() else {
        return false;
    };
    // SPL token account: mint 0..32, owner 32..64, state at 108 (1 = initialized).
    data.len() == TokenAccount::LEN && data[..32] == mint.to_bytes() && data[32..64] == owner.to_bytes() && data[108] == 1
}

/// USDC out of the vault, signed by the config PDA.
fn pay_usdc<'info>(
    config: &Account<'info, Config>,
    vault: &AccountInfo<'info>,
    destination: &AccountInfo<'info>,
    token_program: &AccountInfo<'info>,
    amount: u64,
) -> Result<()> {
    if amount == 0 {
        return Ok(());
    }
    let bump = [config.bump];
    let seeds: &[&[u8]] = &[CONFIG_SEED, &bump];
    let accounts = Transfer { from: vault.clone(), to: destination.clone(), authority: config.to_account_info() };
    token::transfer(CpiContext::new_with_signer(token_program.key(), accounts, &[seeds]), amount)
}

/// True when `account` is an initialized Token-2022 account of `owner` for the
/// USDPR mint (mint at 0, owner at 32, state at 108).
fn usdp_payable(account: &AccountInfo, owner: &Pubkey) -> bool {
    if account.owner != &TOKEN_2022 {
        return false;
    }
    let Ok(data) = account.try_borrow_data() else { return false };
    data.len() >= 165 && data[..32] == USDPR_MINT.to_bytes() && data[32..64] == owner.to_bytes() && data[108] == 1
}

/// A Token-2022 instruction signed by the config PDA (the USDPR mint's authority).
fn config_signed<'info>(config: &Account<'info, Config>, ix: &Instruction, infos: &[AccountInfo<'info>]) -> Result<()> {
    let bump = [config.bump];
    invoke_signed(ix, infos, &[&[CONFIG_SEED, &bump]])?;
    Ok(())
}

/// Mints `shares` of USDPR to `to`.
fn mint_usdp<'info>(
    config: &Account<'info, Config>,
    mint: &AccountInfo<'info>,
    to: &AccountInfo<'info>,
    token_2022: &AccountInfo<'info>,
    shares: u64,
) -> Result<()> {
    if shares == 0 {
        return Ok(());
    }
    let mut data = vec![7u8];
    data.extend_from_slice(&shares.to_le_bytes());
    let accounts =
        vec![AccountMeta::new(mint.key(), false), AccountMeta::new(to.key(), false), AccountMeta::new_readonly(config.key(), true)];
    let ix = Instruction { program_id: TOKEN_2022, accounts, data };
    config_signed(config, &ix, &[mint.clone(), to.clone(), config.to_account_info(), token_2022.clone()])
}

/// Burns `shares` of USDPR from the owner's token account; the owner signs.
fn burn_usdp<'info>(
    owner: &AccountInfo<'info>,
    mint: &AccountInfo<'info>,
    from: &AccountInfo<'info>,
    token_2022: &AccountInfo<'info>,
    shares: u64,
) -> Result<()> {
    let mut data = vec![8u8];
    data.extend_from_slice(&shares.to_le_bytes());
    let accounts =
        vec![AccountMeta::new(from.key(), false), AccountMeta::new(mint.key(), false), AccountMeta::new_readonly(owner.key(), true)];
    invoke(&Instruction { program_id: TOKEN_2022, accounts, data }, &[from.clone(), mint.clone(), owner.clone(), token_2022.clone()])?;
    Ok(())
}

/// Shows `index` on the mint: its multiplier becomes `index / SCALE`, which
/// is what every wallet scales its USDPR balance by. Only ever raises it, and
/// does nothing when there is nothing to raise (`logic::raised_multiplier`;
/// the mint's new multiplier is at 218 of its account). Two things bring an
/// index to Solana: a save (the ledger's, mirrored in the config) and every
/// courier (the ledger's when the withdrawal was sent).
///
/// It is called in front of payouts, so it must not be able to fail where a
/// payout would not: the mint is the fixed one, whose multiplier authority is
/// the config, and a multiplier from an index of at least `SCALE` is one the
/// token program accepts. A mint that is not there yet is left alone.
fn raise_multiplier<'info>(
    config: &Account<'info, Config>,
    mint: &AccountInfo<'info>,
    token_2022: &AccountInfo<'info>,
    index: u128,
) -> Result<()> {
    let multiplier = {
        let data = mint.try_borrow_data()?;
        if data.len() < USDPR_MINT_SPACE {
            return Ok(());
        }
        let mut shown = [0u8; 8];
        shown.copy_from_slice(&data[218..226]);
        match logic::raised_multiplier(index, f64::from_le_bytes(shown)) {
            Some(multiplier) => multiplier.to_le_bytes(),
            None => return Ok(()),
        }
    };
    // ScaledUiAmount::UpdateMultiplier { multiplier, effective_timestamp: 0 (now) }.
    let mut data = vec![43u8, 1];
    data.extend_from_slice(&multiplier);
    data.extend_from_slice(&0i64.to_le_bytes());
    let accounts = vec![AccountMeta::new(mint.key(), false), AccountMeta::new_readonly(config.key(), true)];
    let ix = Instruction { program_id: TOKEN_2022, accounts, data };
    config_signed(config, &ix, &[mint.clone(), config.to_account_info(), token_2022.clone()])
}

/// Upgrade authority stored in an upgradeable-loader `ProgramData` account
/// (bincode: u32 tag 3, u64 slot, Option<Pubkey>).
fn upgrade_authority(program_data: &AccountInfo) -> Option<Pubkey> {
    let data = program_data.try_borrow_data().ok()?;
    if data.len() < 45 || data[0..4] != 3u32.to_le_bytes() || data[12] != 1 {
        return None;
    }
    Some(Pubkey::new_from_array(data[13..45].try_into().ok()?))
}

fn system_transfer<'info>(from: &AccountInfo<'info>, to: &AccountInfo<'info>, amount: u64) -> Result<()> {
    if amount == 0 {
        return Ok(());
    }
    let accounts = system_program::Transfer { from: from.clone(), to: to.clone() };
    system_program::transfer(CpiContext::new(system_program::ID, accounts), amount)
}

// ----- initialize -----

#[derive(Accounts)]
pub struct Initialize<'info> {
    #[account(mut)]
    pub admin: Signer<'info>,
    #[account(init, payer = admin, space = 8 + Config::INIT_SPACE, seeds = [b"config"], bump)]
    pub config: Box<Account<'info, Config>>,
    /// The USDC the program takes (`mint_allowed`): on mainnet Circle's USDC
    /// and nothing else; on devnet a test mint created by the client with
    /// mint authority = config PDA and no freeze authority.
    #[account(
        mut,
        constraint = usdc_mint.decimals == 6 @ Fault::Mint,
        constraint = mint_allowed(&usdc_mint, &config.key()) @ Fault::Mint,
    )]
    pub usdc_mint: Box<Account<'info, Mint>>,
    #[account(init, payer = admin, seeds = [b"usdc-vault"], bump, token::mint = usdc_mint, token::authority = config)]
    pub usdc_vault: Box<Account<'info, TokenAccount>>,
    #[account(init, payer = admin, space = 8 + SolVault::INIT_SPACE, seeds = [b"sol-vault"], bump)]
    pub sol_vault: Box<Account<'info, SolVault>>,
    /// CHECK: This program's ProgramData; only its upgrade authority may
    /// initialize, so nobody can front-run the deployer.
    #[account(address = PROGRAM_DATA_ADDRESS, owner = BPF_LOADER_UPGRADEABLE)]
    pub program_data: UncheckedAccount<'info>,
    pub token_program: Program<'info, Token>,
    pub system_program: Program<'info, System>,
}

/// Mainnet: Circle's USDC, whose authorities are Circle's. Devnet: a test
/// mint the config PDA can mint (the faucet, the AMM fixture), which nobody
/// can freeze.
#[cfg(feature = "mainnet")]
fn mint_allowed(mint: &Account<Mint>, _config: &Pubkey) -> bool {
    mint.key() == USDC_MINT
}
#[cfg(not(feature = "mainnet"))]
fn mint_allowed(mint: &Account<Mint>, config: &Pubkey) -> bool {
    Option::<Pubkey>::from(mint.mint_authority) == Some(*config) && mint.freeze_authority.is_none()
}

pub fn handle_initialize(ctx: Context<Initialize>, params: InitParams) -> Result<()> {
    validate_limits(params.max_margin_usd, params.min_entry_usd, params.max_leverage, params.faucet_interval)?;
    // Mainnet has no faucet and no AMM fixture: nothing can be minted, and
    // no SOL reserve is set up to sell from.
    #[cfg(feature = "mainnet")]
    require!(params.faucet_amount == 0 && params.amm_usd == 0 && params.amm_sol == 0, Fault::Params);
    let a = ctx.accounts;
    require!(upgrade_authority(&a.program_data) == Some(a.admin.key()), Fault::Unauthorized);
    let config = &mut a.config;
    config.admin = a.admin.key();
    config.usdc_mint = a.usdc_mint.key();
    config.usdc_vault = a.usdc_vault.key();
    config.sol_vault = a.sol_vault.key();
    config.usdp_index = logic::SCALE;
    config.max_margin_usd = params.max_margin_usd;
    config.min_entry_usd = params.min_entry_usd;
    config.max_leverage = params.max_leverage;
    config.faucet_amount = params.faucet_amount;
    config.faucet_interval = params.faucet_interval;
    config.amm_usd = params.amm_usd;
    config.amm_sol = params.amm_sol;
    config.bump = ctx.bumps.config;
    config.usdc_vault_bump = ctx.bumps.usdc_vault;
    config.sol_vault_bump = ctx.bumps.sol_vault;
    a.sol_vault.bump = ctx.bumps.sol_vault;

    // The test mint's authority is the config PDA, so the AMM's USD reserve
    // is minted straight into the vault.
    #[cfg(not(feature = "mainnet"))]
    if params.amm_usd > 0 {
        let bump = [config.bump];
        let seeds: &[&[u8]] = &[CONFIG_SEED, &bump];
        let accounts = MintTo {
            mint: a.usdc_mint.to_account_info(),
            to: a.usdc_vault.to_account_info(),
            authority: config.to_account_info(),
        };
        token::mint_to(CpiContext::new_with_signer(a.token_program.key(), accounts, &[seeds]), params.amm_usd)?;
    }
    system_transfer(&a.admin.to_account_info(), &a.sol_vault.to_account_info(), params.amm_sol)
}

// ----- set_params -----

#[derive(Accounts)]
pub struct SetParams<'info> {
    pub admin: Signer<'info>,
    #[account(mut, address = CONFIG_ADDRESS, has_one = admin)]
    pub config: Box<Account<'info, Config>>,
}

pub fn handle_set_params(ctx: Context<SetParams>, params: ParamsArgs) -> Result<()> {
    validate_limits(params.max_margin_usd, params.min_entry_usd, params.max_leverage, params.faucet_interval)?;
    #[cfg(feature = "mainnet")]
    require!(params.faucet_amount == 0, Fault::Params);
    let config = &mut ctx.accounts.config;
    config.paused = params.paused;
    config.max_margin_usd = params.max_margin_usd;
    config.min_entry_usd = params.min_entry_usd;
    config.max_leverage = params.max_leverage;
    config.faucet_amount = params.faucet_amount;
    config.faucet_interval = params.faucet_interval;
    Ok(())
}

// ----- book -----

#[derive(Accounts)]
pub struct InitBook<'info> {
    #[account(mut)]
    pub admin: Signer<'info>,
    #[account(address = CONFIG_ADDRESS, has_one = admin)]
    pub config: Box<Account<'info, Config>>,
    #[account(init, payer = admin, space = 8 + std::mem::size_of::<Book>(), seeds = [b"book"], bump)]
    pub book: AccountLoader<'info, Book>,
    pub system_program: Program<'info, System>,
}

pub fn handle_init_book(ctx: Context<InitBook>) -> Result<()> {
    let mut book = ctx.accounts.book.load_init()?;
    book.admin = ctx.accounts.admin.key();
    book.bump = ctx.bumps.book;
    Ok(())
}

#[delegate]
#[derive(Accounts)]
pub struct DelegateBook<'info> {
    #[account(mut)]
    pub admin: Signer<'info>,
    #[account(address = CONFIG_ADDRESS, has_one = admin)]
    pub config: Box<Account<'info, Config>>,
    /// CHECK: Canonical book PDA, checked by its seeds and by the delegation program.
    #[account(mut, del, seeds = [b"book"], bump)]
    pub book: UncheckedAccount<'info>,
}

pub fn handle_delegate_book(ctx: Context<DelegateBook>) -> Result<()> {
    let config = DelegateConfig { validator: Some(VALIDATOR), commit_frequency_ms: u32::MAX };
    ctx.accounts.delegate_book(&ctx.accounts.admin, &[b"book"], config)?;
    Ok(())
}

// ----- shared ledger -----

#[derive(Accounts)]
pub struct InitLedger<'info> {
    #[account(mut)]
    pub admin: Signer<'info>,
    #[account(address = CONFIG_ADDRESS, has_one = admin)]
    pub config: Box<Account<'info, Config>>,
    #[account(init, payer = admin, space = 8 + std::mem::size_of::<Ledger>(), seeds = [b"ledger2"], bump)]
    pub ledger: AccountLoader<'info, Ledger>,
    pub system_program: Program<'info, System>,
}

/// Creates the ledger: an empty pool with USDPR at one to one. Whatever the
/// vault already holds for the books (nothing on a new deployment; on devnet
/// what `init_usdp` carried over) starts as the pool's USDC, so create it
/// before any trader deposits.
pub fn handle_init_ledger(ctx: Context<InitLedger>) -> Result<()> {
    let mut ledger = ctx.accounts.ledger.load_init()?;
    ledger.bump = ctx.bumps.ledger;
    ledger.usdp_index = logic::SCALE as u64;
    ledger.pool_usdc = ctx.accounts.config.custody_usdc;
    Ok(())
}

#[delegate]
#[derive(Accounts)]
pub struct DelegateLedger<'info> {
    #[account(mut)]
    pub admin: Signer<'info>,
    #[account(address = CONFIG_ADDRESS, has_one = admin)]
    pub config: Box<Account<'info, Config>>,
    /// CHECK: Canonical ledger PDA, checked by its seeds and by the delegation program.
    #[account(mut, del, seeds = [b"ledger2"], bump)]
    pub ledger: UncheckedAccount<'info>,
}

pub fn handle_delegate_ledger(ctx: Context<DelegateLedger>) -> Result<()> {
    let config = DelegateConfig { validator: Some(VALIDATOR), commit_frequency_ms: u32::MAX };
    ctx.accounts.delegate_ledger(&ctx.accounts.admin, &[b"ledger2"], config)?;
    Ok(())
}

// ----- market registry (base) -----
//
// `Markets` is 16,400 bytes, over the 10,240 bytes an account may be created
// at, or grown by, in one instruction (CPI included). So it is created at
// 10,240 and grown by `extend_markets`. Delegation has the same problem: the
// SDK's `delegate_account` creates a same-size buffer PDA by CPI inside the
// delegate instruction, which fails above 10,240. The buffer
// (`["buffer", markets]`, this program) is therefore staged at full size by
// `init_markets` / `extend_markets`, and `delegate_markets` runs the SDK's
// delegation steps around it (copy, zero, assign, DLP `delegate`, close the
// buffer), with the same accounts the `#[delegate]` macro generates.

const MARKETS_SEED: &[u8] = b"markets";
const BUFFER_SEED: &[u8] = ephemeral_rollups_sdk::pda::DELEGATE_BUFFER_TAG;

/// Creates a PDA owned by this program at `space` bytes (rent-exempt, paid by
/// `payer`). Tolerates lamports sent to the address beforehand (transfer +
/// allocate + assign, like Anchor's `init`).
fn create_program_pda<'info>(
    payer: &AccountInfo<'info>,
    target: &AccountInfo<'info>,
    space: usize,
    seeds: &[&[u8]],
) -> Result<()> {
    require!(target.owner == &system_program::ID && target.data_is_empty(), Fault::State);
    let rent = Rent::get()?.minimum_balance(space);
    let signer = &[seeds];
    if target.lamports() == 0 {
        let accounts = system_program::CreateAccount { from: payer.clone(), to: target.clone() };
        return system_program::create_account(
            CpiContext::new_with_signer(system_program::ID, accounts, signer),
            rent,
            space as u64,
            &crate::ID,
        );
    }
    system_transfer(payer, target, rent.saturating_sub(target.lamports()))?;
    let accounts = system_program::Allocate { account_to_allocate: target.clone() };
    system_program::allocate(CpiContext::new_with_signer(system_program::ID, accounts, signer), space as u64)?;
    let accounts = system_program::Assign { account_to_assign: target.clone() };
    system_program::assign(CpiContext::new_with_signer(system_program::ID, accounts, signer), &crate::ID)
}

/// Grows a program-owned account by at most `MAX_ACCOUNT_GROWTH` toward
/// `Markets::SPACE`, topping up its rent from `payer`; creates it at
/// `MAX_ACCOUNT_GROWTH` if it does not exist yet. Returns the new length.
fn grow_toward_full<'info>(payer: &AccountInfo<'info>, target: &AccountInfo<'info>, seeds: &[&[u8]]) -> Result<usize> {
    let full = Markets::SPACE;
    if target.owner == &system_program::ID && target.data_is_empty() {
        create_program_pda(payer, target, full.min(MAX_ACCOUNT_GROWTH), seeds)?;
        return Ok(target.data_len());
    }
    require!(target.owner == &crate::ID, Fault::State);
    let len = target.data_len();
    if len >= full {
        return Ok(len);
    }
    let new_len = full.min(len + MAX_ACCOUNT_GROWTH);
    let rent = Rent::get()?.minimum_balance(new_len);
    system_transfer(payer, target, rent.saturating_sub(target.lamports()))?;
    target.resize(new_len)?;
    Ok(new_len)
}

/// True when `data` is a complete, discriminated `Markets` account.
fn markets_complete(data: &[u8]) -> bool {
    data.len() == Markets::SPACE && data[..8] == *Markets::DISCRIMINATOR
}

#[derive(Accounts)]
pub struct InitMarkets<'info> {
    #[account(mut)]
    pub admin: Signer<'info>,
    #[account(address = CONFIG_ADDRESS, has_one = admin)]
    pub config: Box<Account<'info, Config>>,
    /// CHECK: The registry PDA, created here (system-owned and empty before).
    #[account(mut, seeds = [b"markets"], bump)]
    pub markets: UncheckedAccount<'info>,
    /// CHECK: The registry's delegation buffer PDA, created here.
    #[account(mut, seeds = [ephemeral_rollups_sdk::pda::DELEGATE_BUFFER_TAG, markets.key().as_ref()], bump)]
    pub buffer_markets: UncheckedAccount<'info>,
    pub system_program: Program<'info, System>,
}

pub fn handle_init_markets(ctx: Context<InitMarkets>) -> Result<()> {
    let a = ctx.accounts;
    let admin = a.admin.to_account_info();
    let markets_bump = [ctx.bumps.markets];
    create_program_pda(&admin, &a.markets, MAX_ACCOUNT_GROWTH, &[MARKETS_SEED, &markets_bump])?;
    let markets_key = a.markets.key();
    let buffer_bump = [ctx.bumps.buffer_markets];
    create_program_pda(&admin, &a.buffer_markets, MAX_ACCOUNT_GROWTH, &[BUFFER_SEED, markets_key.as_ref(), &buffer_bump])
}

#[derive(Accounts)]
pub struct ExtendMarkets<'info> {
    #[account(mut)]
    pub admin: Signer<'info>,
    #[account(address = CONFIG_ADDRESS, has_one = admin)]
    pub config: Box<Account<'info, Config>>,
    /// CHECK: The registry PDA being grown (program-owned until delegated).
    #[account(mut, seeds = [b"markets"], bump, owner = crate::ID)]
    pub markets: UncheckedAccount<'info>,
    /// CHECK: The registry's delegation buffer PDA, grown alongside (created if missing).
    #[account(mut, seeds = [ephemeral_rollups_sdk::pda::DELEGATE_BUFFER_TAG, markets.key().as_ref()], bump)]
    pub buffer_markets: UncheckedAccount<'info>,
    pub system_program: Program<'info, System>,
}

pub fn handle_extend_markets(ctx: Context<ExtendMarkets>) -> Result<()> {
    let a = ctx.accounts;
    let admin = a.admin.to_account_info();
    let markets_bump = [ctx.bumps.markets];
    let len = grow_toward_full(&admin, &a.markets, &[MARKETS_SEED, &markets_bump])?;
    if len == Markets::SPACE {
        let mut data = a.markets.try_borrow_mut_data()?;
        if data[..8] != *Markets::DISCRIMINATOR {
            // Fresh registry: count 0 (bytes are zero), bump at offset 8 + 2.
            data[..8].copy_from_slice(Markets::DISCRIMINATOR);
            data[8 + 2] = ctx.bumps.markets;
        }
    }
    let markets_key = a.markets.key();
    let buffer_bump = [ctx.bumps.buffer_markets];
    grow_toward_full(&admin, &a.buffer_markets, &[BUFFER_SEED, markets_key.as_ref(), &buffer_bump])?;
    Ok(())
}

/// Same accounts, in the same order, as `#[delegate]` generates for `DelegateBook`.
#[derive(Accounts)]
pub struct DelegateMarkets<'info> {
    #[account(mut)]
    pub admin: Signer<'info>,
    #[account(address = CONFIG_ADDRESS, has_one = admin)]
    pub config: Box<Account<'info, Config>>,
    /// CHECK: The registry's delegation buffer, staged at full size by
    /// `init_markets` / `extend_markets`; closed to the admin here.
    #[account(mut, seeds = [ephemeral_rollups_sdk::pda::DELEGATE_BUFFER_TAG, markets.key().as_ref()], bump)]
    pub buffer_markets: UncheckedAccount<'info>,
    /// CHECK: The delegation record account (checked by the delegation program).
    #[account(
        mut, seeds = [ephemeral_rollups_sdk::pda::DELEGATION_RECORD_TAG, markets.key().as_ref()],
        bump, seeds::program = delegation_program.key()
    )]
    pub delegation_record_markets: UncheckedAccount<'info>,
    /// CHECK: The delegation metadata account (checked by the delegation program).
    #[account(
        mut, seeds = [ephemeral_rollups_sdk::pda::DELEGATION_METADATA_TAG, markets.key().as_ref()],
        bump, seeds::program = delegation_program.key()
    )]
    pub delegation_metadata_markets: UncheckedAccount<'info>,
    /// CHECK: Canonical registry PDA; must be complete (full size, discriminated).
    #[account(mut, seeds = [b"markets"], bump, owner = crate::ID)]
    pub markets: UncheckedAccount<'info>,
    /// CHECK: This program.
    #[account(address = crate::ID)]
    pub owner_program: UncheckedAccount<'info>,
    /// CHECK: The delegation program.
    #[account(address = DLP)]
    pub delegation_program: UncheckedAccount<'info>,
    pub system_program: Program<'info, System>,
}

pub fn handle_delegate_markets(ctx: Context<DelegateMarkets>) -> Result<()> {
    use ephemeral_rollups_sdk::cpi::cpi_delegate;
    use ephemeral_rollups_sdk::types::DelegateAccountArgs;
    use ephemeral_rollups_sdk::utils::close_pda_with_system_transfer;

    let a = ctx.accounts;
    let markets = a.markets.to_account_info();
    let buffer = a.buffer_markets.to_account_info();
    require!(markets_complete(&markets.try_borrow_data()?), Fault::State);
    require!(buffer.owner == &crate::ID && buffer.data_len() == markets.data_len(), Fault::State);

    let markets_bump = [ctx.bumps.markets];
    let markets_seeds: &[&[u8]] = &[MARKETS_SEED, &markets_bump];
    let markets_key = markets.key();
    let buffer_bump = [ctx.bumps.buffer_markets];
    let buffer_seeds: &[&[u8]] = &[BUFFER_SEED, markets_key.as_ref(), &buffer_bump];

    // The SDK's `delegate_account` steps, with the buffer already in place.
    buffer.try_borrow_mut_data()?.copy_from_slice(&markets.try_borrow_data()?);
    markets.try_borrow_mut_data()?.fill(0);
    markets.assign(&system_program::ID);
    let accounts = system_program::Assign { account_to_assign: markets.clone() };
    system_program::assign(CpiContext::new_with_signer(system_program::ID, accounts, &[markets_seeds]), &DLP)?;

    let args = DelegateAccountArgs {
        commit_frequency_ms: u32::MAX,
        seeds: vec![MARKETS_SEED.to_vec()],
        validator: Some(VALIDATOR),
    };
    cpi_delegate(
        &a.admin.to_account_info(),
        &markets,
        &a.owner_program.to_account_info(),
        &buffer,
        &a.delegation_record_markets.to_account_info(),
        &a.delegation_metadata_markets.to_account_info(),
        &a.system_program.to_account_info(),
        &[markets_seeds],
        args,
    )?;
    close_pda_with_system_transfer(&buffer, &[buffer_seeds], &a.admin.to_account_info(), &a.system_program.to_account_info())?;
    Ok(())
}

// ----- trader setup -----

#[derive(Accounts)]
pub struct SetupTrader<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,
    #[account(address = CONFIG_ADDRESS)]
    pub config: Box<Account<'info, Config>>,
    #[account(address = config.usdc_mint)]
    pub usdc_mint: Box<Account<'info, Mint>>,
    #[account(
        init_if_needed,
        payer = owner,
        associated_token::mint = usdc_mint,
        associated_token::authority = owner,
        associated_token::token_program = token_program,
    )]
    pub owner_usdc: Box<Account<'info, TokenAccount>>,
    /// Created here, or kept from an earlier `close_trader` (it still held a
    /// balance, pPERPS or rewards). Its PDA is seeded by the signer.
    #[account(init_if_needed, payer = owner, space = 8 + Custody::INIT_SPACE, seeds = [b"custody2", owner.key().as_ref()], bump)]
    pub custody: Box<Account<'info, Custody>>,
    #[account(init, payer = owner, space = 8 + Trader::INIT_SPACE, seeds = [b"trader2", owner.key().as_ref()], bump)]
    pub trader: Box<Account<'info, Trader>>,
    pub token_program: Program<'info, Token>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
}

pub fn handle_setup_trader(ctx: Context<SetupTrader>, credit_lamports: u64) -> Result<()> {
    require!(credit_lamports >= MIN_TRADER_CREDIT, Fault::Funds);
    let a = ctx.accounts;
    let owner = a.owner.key();
    // A new custody is all zero; a kept one already names its owner.
    if a.custody.owner == Pubkey::default() {
        a.custody.owner = owner;
        a.custody.bump = ctx.bumps.custody;
        // The generation tag: ledger entries of an earlier custody never match it.
        a.custody.legacy_last_claim_id = Clock::get()?.unix_timestamp as u64;
    }
    require_keys_eq!(a.custody.owner, owner, Fault::Binding);

    let trader = &mut a.trader;
    trader.owner = owner;
    trader.usdc_mint = a.usdc_mint.key();
    trader.owner_usdc = a.owner_usdc.key();
    trader.bump = ctx.bumps.trader;
    trader.layout = SETTLE_LAYOUT;
    // Over a kept custody the counters continue from what base has applied.
    logic::seed_trader(trader, &a.custody)?;
    trader.custody_generation = a.custody.legacy_last_claim_id;
    trader.committed_fingerprint = logic::fingerprint(trader);

    // Crank rent + commit fees are paid from the trader PDA.
    system_transfer(&a.owner.to_account_info(), &a.trader.to_account_info(), credit_lamports)
}

#[delegate]
#[derive(Accounts)]
pub struct DelegateTrader<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,
    /// CHECK: Canonical trader PDA, checked by its seeds and by the delegation program.
    #[account(mut, del, seeds = [b"trader2", owner.key().as_ref()], bump)]
    pub trader: UncheckedAccount<'info>,
}

pub fn handle_delegate_trader(ctx: Context<DelegateTrader>) -> Result<()> {
    let owner = ctx.accounts.owner.key();
    let config = DelegateConfig { validator: Some(VALIDATOR), commit_frequency_ms: u32::MAX };
    ctx.accounts.delegate_trader(&ctx.accounts.owner, &[b"trader2", owner.as_ref()], config)?;
    Ok(())
}

// ----- deposit -----

#[derive(Accounts)]
pub struct Deposit<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,
    #[account(mut, address = CONFIG_ADDRESS)]
    pub config: Box<Account<'info, Config>>,
    #[account(mut, seeds = [b"custody2", owner.key().as_ref()], bump = custody.bump, has_one = owner)]
    pub custody: Box<Account<'info, Custody>>,
    /// CHECK: The owner's USDC account; the token program checks it. Not
    /// touched by a USDPR deposit.
    #[account(mut)]
    pub owner_usdc: UncheckedAccount<'info>,
    /// CHECK: The config's USDC vault; the token program checks the mint.
    #[account(mut, address = config.usdc_vault)]
    pub usdc_vault: UncheckedAccount<'info>,
    /// CHECK: Fixed address.
    #[account(mut, address = USDPR_MINT)]
    pub usdp_mint: UncheckedAccount<'info>,
    /// CHECK: The owner's USDPR account; the token program checks it. Not
    /// touched by a USDC deposit.
    #[account(mut)]
    pub owner_usdp: UncheckedAccount<'info>,
    pub token_program: Program<'info, Token>,
    /// CHECK: Fixed address.
    #[account(address = TOKEN_2022)]
    pub token_2022: UncheckedAccount<'info>,
}

/// Moves USDC, or USDPR (`amount` is then shares, the wallet's raw token
/// amount), from the wallet into the trading account. The rollup credits it
/// at its next sync.
pub fn handle_deposit(ctx: Context<Deposit>, collateral: u8, amount: u64) -> Result<()> {
    let a = ctx.accounts;
    require!(!a.config.paused, Fault::Paused);
    require!(amount > 0, Fault::Amount);
    require!(collateral <= USDPR, Fault::Collateral);
    let credited = if collateral == USDPR {
        let (mint, token_2022) = (a.usdp_mint.to_account_info(), a.token_2022.to_account_info());
        // The tokens are burned; the same number of shares is credited on
        // the rollup at the next sync. They exist all along in the pool's count.
        burn_usdp(&a.owner.to_account_info(), &mint, &a.owner_usdp.to_account_info(), &token_2022, amount)?;
        a.custody.usdp_deposited = logic::add(a.custody.usdp_deposited, amount)?;
        amount
    } else {
        let accounts = Transfer {
            from: a.owner_usdc.to_account_info(),
            to: a.usdc_vault.to_account_info(),
            authority: a.owner.to_account_info(),
        };
        token::transfer(CpiContext::new(a.token_program.key(), accounts), amount)?;
        a.custody.usdc_deposited = logic::add(a.custody.usdc_deposited, amount)?;
        a.config.custody_usdc = logic::add(a.config.custody_usdc, amount)?;
        amount
    };
    emit!(Deposited { owner: a.owner.key(), collateral, amount: credited });
    Ok(())
}

// ----- apply (Magic Action target) -----

/// Account order is mirrored by `er::apply_metas`.
#[derive(Accounts)]
pub struct Apply<'info> {
    #[account(mut, address = CONFIG_ADDRESS)]
    pub config: Box<Account<'info, Config>>,
    #[account(mut, seeds = [b"custody2", custody.owner.as_ref()], bump = custody.bump)]
    pub custody: Box<Account<'info, Custody>>,
    /// CHECK: The committed Trader, owned by the delegation program while
    /// delegated, or the Trader itself once undelegated (owned by this
    /// program; its counters were written on the rollup and returned by the
    /// delegation program, or seeded from this custody by `setup_trader`).
    /// Canonical PDA and discriminator are checked in the handler.
    #[account(constraint = trader.owner == &DLP || trader.owner == &crate::ID @ Fault::Snapshot)]
    pub trader: UncheckedAccount<'info>,
    /// CHECK: The config's USDC vault; the token program checks the mint.
    #[account(mut, address = config.usdc_vault)]
    pub usdc_vault: UncheckedAccount<'info>,
    /// CHECK: Where the owner's USDC is sent: any token account of theirs for
    /// the config mint (checked in the handler by `usdc_payable`). An account
    /// that cannot be paid does not fail `apply`: everything is settled and the
    /// withdrawal waits in `Custody.withdraw_due` until `apply` or `pay_head`
    /// is called with one that can.
    #[account(mut)]
    pub owner_usdc: UncheckedAccount<'info>,
    /// CHECK: Fixed address.
    #[account(mut, address = USDPR_MINT)]
    pub usdp_mint: UncheckedAccount<'info>,
    /// CHECK: Where the owner's USDPR is minted: a USDPR token account of theirs
    /// (`usdp_payable`). One that cannot be paid leaves the withdrawal waiting
    /// in `Custody.usdp_due` for a later `apply`.
    #[account(mut)]
    pub owner_usdp: UncheckedAccount<'info>,
    pub token_program: Program<'info, Token>,
    /// CHECK: Fixed address.
    #[account(address = TOKEN_2022)]
    pub token_2022: UncheckedAccount<'info>,
}

fn load_snapshot(a: &Apply) -> Result<Box<TraderSnapshot>> {
    let owner = a.custody.owner;
    let (expected, _) = Pubkey::find_program_address(&[b"trader2", owner.as_ref()], &crate::ID);
    require_keys_eq!(a.trader.key(), expected, Fault::Binding);
    let snapshot = Box::new(TraderSnapshot::decode(&a.trader.try_borrow_data()?)?);
    require_keys_eq!(snapshot.owner, owner, Fault::Binding);
    require_keys_eq!(snapshot.usdc_mint, a.config.usdc_mint, Fault::Binding);
    Ok(snapshot)
}

/// A wallet credit the runtime would reject for leaving it below rent.
fn sol_payable(to: &AccountInfo, amount: u64) -> Result<bool> {
    let after = to.lamports().saturating_add(amount);
    Ok(amount == 0 || after >= Rent::get()?.minimum_balance(to.data_len()))
}

/// Debits the program-owned SOL vault, keeping it rent-exempt.
fn pay_sol(vault: &AccountInfo, to: &AccountInfo, amount: u64) -> Result<()> {
    if amount == 0 {
        return Ok(());
    }
    let left = logic::sub(vault.lamports(), amount)?;
    require!(left >= Rent::get()?.minimum_balance(vault.data_len()), Fault::Funds);
    **vault.try_borrow_mut_lamports()? = left;
    **to.try_borrow_mut_lamports()? = logic::add(to.lamports(), amount)?;
    Ok(())
}

/// The accounts a settlement pays through.
struct Payout<'a, 'info> {
    usdc_vault: &'a AccountInfo<'info>,
    owner_usdc: &'a AccountInfo<'info>,
    usdp_mint: &'a AccountInfo<'info>,
    owner_usdp: &'a AccountInfo<'info>,
    token_program: &'a AccountInfo<'info>,
    token_2022: &'a AccountInfo<'info>,
}

/// Sends the owner what `snapshot` says left the trading account: USDC from
/// the vault, USDPR minted share for share. The one settlement both roads end
/// in: the trader's own commit (`apply`) and a courier's (`apply_courier`).
///
/// `usdp_index` is what a share was worth when a courier was sent (0: none).
/// The mint shows it first, so the USDPR minted here, and every USDPR already
/// in a wallet, is shown at that worth.
fn settle<'info>(
    config: &mut Account<'info, Config>,
    custody: &mut Account<'info, Custody>,
    snapshot: &TraderSnapshot,
    p: &Payout<'_, 'info>,
    usdp_index: u64,
) -> Result<()> {
    raise_multiplier(config, p.usdp_mint, p.token_2022, usdp_index as u128)?;
    let owner = custody.owner;
    let usdc_ok = usdc_payable(p.owner_usdc, &config.usdc_mint, &owner);
    let usdp_ok = usdp_payable(p.owner_usdp, &owner);
    let out = logic::apply_snapshot_with(config, custody, snapshot, usdc_ok, usdp_ok)?;

    pay_usdc(config, p.usdc_vault, p.owner_usdc, p.token_program, out.usdc_paid)?;
    mint_usdp(config, p.usdp_mint, p.owner_usdp, p.token_2022, out.usdp_minted)?;
    emit!(Applied {
        owner,
        usdc_withdrawn: out.usdc_withdrawn,
        usdc_paid: out.usdc_paid,
        usdc_due: custody.withdraw_due,
        usdp_withdrawn: out.usdp_withdrawn,
        usdp_minted: out.usdp_minted,
        usdp_due: custody.usdp_due,
    });
    Ok(())
}

/// Sends the owner what the committed Trader says left the trading account.
/// Results are not settled here: they are final on the rollup.
pub fn handle_apply(ctx: Context<Apply>) -> Result<()> {
    // Remaining accounts (escrow accounts appended by the DLP) are ignored.
    let a = ctx.accounts;
    let snapshot = load_snapshot(a)?;
    let payout = Payout {
        usdc_vault: &a.usdc_vault.to_account_info(),
        owner_usdc: &a.owner_usdc.to_account_info(),
        usdp_mint: &a.usdp_mint.to_account_info(),
        owner_usdp: &a.owner_usdp.to_account_info(),
        token_program: &a.token_program.to_account_info(),
        token_2022: &a.token_2022.to_account_info(),
    };
    // A committed Trader carries no index of its own.
    settle(&mut a.config, &mut a.custody, &snapshot, &payout, 0)
}

// ----- couriers: the second road to Solana -----

fn courier_address(index: u32) -> Pubkey {
    Pubkey::find_program_address(&[b"courier".as_ref(), index.to_le_bytes().as_ref()], &crate::ID).0
}

#[derive(Accounts)]
#[instruction(index: u32)]
pub struct InitCourier<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    #[account(init, payer = payer, space = 8 + Courier::INIT_SPACE, seeds = [b"courier", index.to_le_bytes().as_ref()], bump)]
    pub courier: Box<Account<'info, Courier>>,
    pub system_program: Program<'info, System>,
}

/// Permissionless: creates courier `index` with `credit_lamports` for what its
/// commits cost. It carries nothing until it is delegated and loaded on the
/// rollup.
pub fn handle_init_courier(ctx: Context<InitCourier>, index: u32, credit_lamports: u64) -> Result<()> {
    require!(credit_lamports >= MIN_COURIER_CREDIT, Fault::Funds);
    let a = ctx.accounts;
    a.courier.index = index;
    a.courier.bump = ctx.bumps.courier;
    system_transfer(&a.payer.to_account_info(), &a.courier.to_account_info(), credit_lamports)
}

#[delegate]
#[derive(Accounts)]
#[instruction(index: u32)]
pub struct DelegateCourier<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    /// CHECK: Canonical courier PDA, checked by its seeds and by the delegation program.
    #[account(mut, del, seeds = [b"courier", index.to_le_bytes().as_ref()], bump)]
    pub courier: UncheckedAccount<'info>,
}

/// Permissionless: delegates courier `index` to the ER validator.
pub fn handle_delegate_courier(ctx: Context<DelegateCourier>, index: u32) -> Result<()> {
    let config = DelegateConfig { validator: Some(VALIDATOR), commit_frequency_ms: u32::MAX };
    let index = index.to_le_bytes();
    let seeds: [&[u8]; 2] = [b"courier", &index];
    ctx.accounts.delegate_courier(&ctx.accounts.payer, &seeds, config)?;
    Ok(())
}

/// Account order is mirrored by `er::courier_metas`: `Apply` with the courier
/// in the trader's place.
#[derive(Accounts)]
pub struct ApplyCourier<'info> {
    #[account(mut, address = CONFIG_ADDRESS)]
    pub config: Box<Account<'info, Config>>,
    #[account(mut, seeds = [b"custody2", custody.owner.as_ref()], bump = custody.bump)]
    pub custody: Box<Account<'info, Custody>>,
    /// CHECK: A committed courier, owned by the delegation program while
    /// delegated (its data is what the validator committed), or by this
    /// program (only `init_courier` writes one here, and that writes no
    /// message). Canonical PDA and discriminator are checked in the handler.
    #[account(constraint = courier.owner == &DLP || courier.owner == &crate::ID @ Fault::Snapshot)]
    pub courier: UncheckedAccount<'info>,
    /// CHECK: The config's USDC vault; the token program checks the mint.
    #[account(mut, address = config.usdc_vault)]
    pub usdc_vault: UncheckedAccount<'info>,
    /// CHECK: As in `Apply`: one that cannot be paid leaves the withdrawal in
    /// `Custody.withdraw_due`.
    #[account(mut)]
    pub owner_usdc: UncheckedAccount<'info>,
    /// CHECK: Fixed address.
    #[account(mut, address = USDPR_MINT)]
    pub usdp_mint: UncheckedAccount<'info>,
    /// CHECK: As in `Apply`: one that cannot be paid leaves the withdrawal in
    /// `Custody.usdp_due`.
    #[account(mut)]
    pub owner_usdp: UncheckedAccount<'info>,
    pub token_program: Program<'info, Token>,
    /// CHECK: Fixed address.
    #[account(address = TOKEN_2022)]
    pub token_2022: UncheckedAccount<'info>,
}

/// Permissionless. Target of a courier's post-commit action: pays the custody
/// owner what the courier's message says left their trading account, exactly
/// as `apply` does from the trader's own commit. The counters are cumulative,
/// so whichever road arrives second, or again, pays nothing.
pub fn handle_apply_courier(ctx: Context<ApplyCourier>) -> Result<()> {
    // Remaining accounts (escrow accounts appended by the DLP) are ignored.
    let a = ctx.accounts;
    let courier = Courier::try_deserialize(&mut &a.courier.try_borrow_data()?[..]).map_err(|_| error!(Fault::Snapshot))?;
    require_keys_eq!(a.courier.key(), courier_address(courier.index), Fault::Binding);
    let snapshot = logic::courier_snapshot(&courier, &a.custody, a.config.usdc_mint).ok_or(Fault::Courier)?;
    let payout = Payout {
        usdc_vault: &a.usdc_vault.to_account_info(),
        owner_usdc: &a.owner_usdc.to_account_info(),
        usdp_mint: &a.usdp_mint.to_account_info(),
        owner_usdp: &a.owner_usdp.to_account_info(),
        token_program: &a.token_program.to_account_info(),
        token_2022: &a.token_2022.to_account_info(),
    };
    settle(&mut a.config, &mut a.custody, &snapshot, &payout, courier.usdp_index)
}

// ----- close_trader (Magic Action target after undelegation) -----

/// Account order is mirrored by `er::close_trader_metas`.
#[derive(Accounts)]
pub struct CloseTrader<'info> {
    #[account(address = CONFIG_ADDRESS)]
    pub config: Box<Account<'info, Config>>,
    #[account(mut, seeds = [b"custody2", custody.owner.as_ref()], bump = custody.bump)]
    pub custody: Box<Account<'info, Custody>>,
    /// CHECK: The custody owner's Trader PDA. The handler checks the address,
    /// that this program owns it (undelegated) and its state.
    #[account(mut)]
    pub trader: UncheckedAccount<'info>,
    /// CHECK: Bound to the custody owner; receives the lamports. Must sign
    /// unless the trader is marked for closing.
    #[account(mut, address = custody.owner)]
    pub owner: UncheckedAccount<'info>,
}

/// The undelegated Trader of `owner` at its canonical PDA. A delegated one
/// (owned by the delegation program) is refused with `Delegated`.
#[inline(never)]
fn load_undelegated_trader(account: &AccountInfo, owner: &Pubkey) -> Result<Box<Trader>> {
    let (expected, _) = Pubkey::find_program_address(&[b"trader2", owner.as_ref()], &crate::ID);
    require_keys_eq!(account.key(), expected, Fault::Binding);
    require!(account.owner != &DLP, Fault::Delegated);
    require!(account.owner == &crate::ID, Fault::Binding);
    let trader = Box::new(Trader::try_deserialize(&mut &account.try_borrow_data()?[..])?);
    require_keys_eq!(trader.owner, *owner, Fault::Binding);
    Ok(trader)
}

/// Closes a program-owned account: all its lamports go to `to`. Returns them.
fn close_to(account: &AccountInfo, to: &AccountInfo) -> Result<u64> {
    let lamports = account.lamports();
    **to.try_borrow_mut_lamports()? = logic::add(to.lamports(), lamports)?;
    **account.try_borrow_mut_lamports()? = 0;
    account.assign(&system_program::ID);
    account.resize(0)?;
    Ok(lamports)
}

pub fn handle_close_trader(ctx: Context<CloseTrader>) -> Result<()> {
    // Remaining accounts (escrow accounts appended by the DLP) are ignored.
    let a = ctx.accounts;
    let owner = a.owner.to_account_info();
    let trader_info = a.trader.to_account_info();
    let trader = load_undelegated_trader(&trader_info, &a.custody.owner)?;
    require!(owner.is_signer || logic::closing(&trader), Fault::Unauthorized);
    logic::check_closable(&trader, &a.custody)?;
    let trader_lamports = close_to(&trader_info, &owner)?;

    // The custody goes too when it holds nothing. Otherwise (a deposit the
    // trader never saw, or a withdrawal still to be sent) it stays and
    // remembers what this trader had been credited with.
    let custody_closed = logic::custody_empty(&a.custody, &trader);
    let custody_lamports = if custody_closed {
        close_to(&a.custody.to_account_info(), &owner)?
    } else {
        logic::keep_custody(&mut a.custody, &trader);
        0
    };

    emit!(TraderClosed { owner: owner.key(), trader_lamports, custody_closed, custody_lamports });
    Ok(())
}

// ----- USDPR: the mint -----

#[derive(Accounts)]
pub struct InitUsdp<'info> {
    #[account(mut)]
    pub admin: Signer<'info>,
    #[account(mut, address = CONFIG_ADDRESS, has_one = admin)]
    pub config: Box<Account<'info, Config>>,
    /// CHECK: The USDPR mint PDA, created here.
    #[account(mut, seeds = [b"usdp"], bump)]
    pub usdp_mint: UncheckedAccount<'info>,
    /// CHECK: Fixed address.
    #[account(address = TOKEN_2022)]
    pub token_2022: UncheckedAccount<'info>,
    pub system_program: Program<'info, System>,
}

/// Creates the USDPR mint (Token-2022, scaled UI amount, six decimals, mint
/// and multiplier authority: the config PDA) and starts the index at one to
/// one. A config from before USDPR starts over: what the earlier reward
/// system and its trader accounts still held in the vault becomes the pool's.
pub fn handle_init_usdp(ctx: Context<InitUsdp>) -> Result<()> {
    let bump = [ctx.bumps.usdp_mint];
    let seeds: &[&[u8]] = &[b"usdp", &bump];
    let a = ctx.accounts;
    require!(a.usdp_mint.data_is_empty() && a.usdp_mint.owner == &system_program::ID, Fault::State);
    let (mint, token_2022) = (a.usdp_mint.to_account_info(), a.token_2022.to_account_info());

    // Transfer + allocate + assign: a mint address somebody sent lamports to
    // cannot block the creation.
    let rent = Rent::get()?.minimum_balance(USDPR_MINT_SPACE);
    system_transfer(&a.admin.to_account_info(), &mint, rent.saturating_sub(mint.lamports()))?;
    let system = a.system_program.key();
    system_program::allocate(
        CpiContext::new_with_signer(system, system_program::Allocate { account_to_allocate: mint.clone() }, &[seeds]),
        USDPR_MINT_SPACE as u64,
    )?;
    system_program::assign(
        CpiContext::new_with_signer(system, system_program::Assign { account_to_assign: mint.clone() }, &[seeds]),
        &TOKEN_2022,
    )?;

    // ScaledUiAmount::Initialize { authority, multiplier: 1.0 }, then InitializeMint2.
    let authority = a.config.key();
    let mut data = vec![43u8, 0];
    data.extend_from_slice(authority.as_ref());
    data.extend_from_slice(&1f64.to_le_bytes());
    let accounts = vec![AccountMeta::new(mint.key(), false)];
    invoke(&Instruction { program_id: TOKEN_2022, accounts: accounts.clone(), data }, &[mint.clone(), token_2022.clone()])?;
    let mut data = vec![20u8, USDPR_DECIMALS];
    data.extend_from_slice(authority.as_ref());
    data.push(0);
    invoke(&Instruction { program_id: TOKEN_2022, accounts, data }, &[mint.clone(), token_2022.clone()])?;

    // A config from before USDPR starts over: what the earlier system and its
    // trader accounts still held in the vault (the payout pool, undistributed
    // rewards, rewards owed, the rewards bucket) becomes USDC held for the
    // books, which `init_ledger` hands to the pool. On a new config all of it
    // is zero.
    let c = &mut a.config;
    let leftover = logic::add(logic::add(c.treasury, c.synced_sdice_burn)?, logic::add(c.synced_gas, c.pending[0])?)?;
    c.custody_usdc = logic::add(c.custody_usdc, leftover)?;
    c.pending[0] = 0;
    (c.synced_operations, c.synced_burn, c.synced_sdice_rewards, c.synced_sdice_burn, c.synced_gas) = (0, 0, 0, 0, 0);
    (c.treasury, c.total_rewards, c.reserved_a, c.reserved_b, c.reserved_c) = (0, 0, 0, 0, 0);
    c.usdp_shares = 0;
    c.usdp_index = logic::SCALE;
    Ok(())
}

// ----- USDPR: its name -----

#[derive(Accounts)]
pub struct NameToken<'info> {
    /// Pays for the record and becomes its update authority.
    #[account(mut)]
    pub admin: Signer<'info>,
    #[account(address = CONFIG_ADDRESS, has_one = admin)]
    pub config: Box<Account<'info, Config>>,
    /// CHECK: The USDPR mint.
    #[account(mut, address = USDPR_MINT)]
    pub usdp_mint: UncheckedAccount<'info>,
    /// CHECK: The mint's Metaplex metadata account, created here.
    #[account(mut, address = USDPR_METADATA)]
    pub metadata: UncheckedAccount<'info>,
    /// CHECK: Fixed address.
    #[account(address = TOKEN_METADATA)]
    pub token_metadata: UncheckedAccount<'info>,
    /// CHECK: Fixed address.
    #[account(address = TOKEN_2022)]
    pub token_2022: UncheckedAccount<'info>,
    pub system_program: Program<'info, System>,
    /// CHECK: Fixed address.
    #[account(address = INSTRUCTIONS_SYSVAR)]
    pub instructions: UncheckedAccount<'info>,
}

/// Creates the USDPR mint's Metaplex metadata record: Metaplex's `Create`
/// (the one instruction it accepts for a Token-2022 mint), signed by the
/// config PDA as the mint's authority. A fungible token: no creators, no
/// royalty, no collection, no edition. The record stays changeable by its
/// update authority, the admin. Metaplex refuses a second record for the
/// same mint, so this runs once.
pub fn handle_name_token(ctx: Context<NameToken>, name: String, symbol: String, uri: String) -> Result<()> {
    let a = ctx.accounts;
    // Create = 42, CreateArgs::V1 = 0, then the asset data in Borsh.
    let mut data = vec![42u8, 0];
    for text in [&name, &symbol, &uri] {
        data.extend_from_slice(&(text.len() as u32).to_le_bytes());
        data.extend_from_slice(text.as_bytes());
    }
    data.extend_from_slice(&[
        0, 0, // seller fee basis points: none
        0, // creators: none
        0, // primary sale happened: no
        1, // mutable
        2, // token standard: fungible
        0, 0, 0, 0, // collection, uses, collection details, rule set: none
        1, USDPR_DECIMALS, // decimals
        0, // print supply: none
    ]);
    let (admin, config) = (a.admin.key(), a.config.key());
    let accounts = vec![
        AccountMeta::new(a.metadata.key(), false),
        // No master edition: Metaplex reads its own address as "none".
        AccountMeta::new_readonly(TOKEN_METADATA, false),
        AccountMeta::new(a.usdp_mint.key(), false),
        // The mint's authority.
        AccountMeta::new_readonly(config, true),
        // The payer, and then the update authority.
        AccountMeta::new(admin, true),
        AccountMeta::new(admin, true),
        AccountMeta::new_readonly(system_program::ID, false),
        AccountMeta::new_readonly(INSTRUCTIONS_SYSVAR, false),
        AccountMeta::new_readonly(TOKEN_2022, false),
    ];
    let ix = Instruction { program_id: TOKEN_METADATA, accounts, data };
    let infos = [
        a.metadata.to_account_info(),
        a.token_metadata.to_account_info(),
        a.usdp_mint.to_account_info(),
        a.config.to_account_info(),
        a.admin.to_account_info(),
        a.system_program.to_account_info(),
        a.instructions.to_account_info(),
        a.token_2022.to_account_info(),
    ];
    config_signed(&a.config, &ix, &infos)
}

// ----- faucet (devnet test USDC) -----

#[cfg(not(feature = "mainnet"))]
#[derive(Accounts)]
pub struct Faucet<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,
    #[account(address = CONFIG_ADDRESS)]
    pub config: Box<Account<'info, Config>>,
    #[account(mut, address = config.usdc_mint)]
    pub usdc_mint: Box<Account<'info, Mint>>,
    #[account(init_if_needed, payer = owner, space = 8 + FaucetRecord::INIT_SPACE, seeds = [b"faucet", owner.key().as_ref()], bump)]
    pub faucet_record: Box<Account<'info, FaucetRecord>>,
    #[account(
        init_if_needed,
        payer = owner,
        associated_token::mint = usdc_mint,
        associated_token::authority = owner,
        associated_token::token_program = token_program,
    )]
    pub owner_usdc: Box<Account<'info, TokenAccount>>,
    pub token_program: Program<'info, Token>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
}

#[cfg(not(feature = "mainnet"))]
pub fn handle_faucet(ctx: Context<Faucet>) -> Result<()> {
    let a = ctx.accounts;
    let now = Clock::get()?.unix_timestamp;
    let record = &mut a.faucet_record;
    require!(a.config.faucet_amount > 0, Fault::Faucet);
    require!(record.last == 0 || now - record.last >= a.config.faucet_interval, Fault::Faucet);
    record.last = now;
    record.bump = ctx.bumps.faucet_record;

    let bump = [a.config.bump];
    let seeds: &[&[u8]] = &[CONFIG_SEED, &bump];
    let accounts = MintTo {
        mint: a.usdc_mint.to_account_info(),
        to: a.owner_usdc.to_account_info(),
        authority: a.config.to_account_info(),
    };
    token::mint_to(CpiContext::new_with_signer(a.token_program.key(), accounts, &[seeds]), a.config.faucet_amount)
}

// ----- withdraw_reserve -----

#[derive(Accounts)]
pub struct WithdrawReserve<'info> {
    pub admin: Signer<'info>,
    #[account(mut, address = CONFIG_ADDRESS, has_one = admin)]
    pub config: Box<Account<'info, Config>>,
    /// CHECK: The config's USDC vault; the token program checks the mint.
    #[account(mut, address = config.usdc_vault)]
    pub usdc_vault: UncheckedAccount<'info>,
    #[account(mut, token::mint = config.usdc_mint)]
    pub destination: Box<Account<'info, TokenAccount>>,
    pub token_program: Program<'info, Token>,
}

pub fn handle_withdraw_reserve(ctx: Context<WithdrawReserve>, bucket: u8, amount: u64) -> Result<()> {
    // Bucket 5 (operations, 1% of every loss) is paid by `claim_operations`.
    require!((1..=4).contains(&bucket), Fault::Bucket);
    require!(amount > 0, Fault::Amount);
    let a = ctx.accounts;
    let pending = &mut a.config.pending[bucket as usize];
    *pending = logic::sub(*pending, amount)?;
    pay_usdc(
        &a.config,
        &a.usdc_vault.to_account_info(),
        &a.destination.to_account_info(),
        &a.token_program.to_account_info(),
        amount,
    )
}

// ----- claim_operations -----

#[derive(Accounts)]
pub struct ClaimOperations<'info> {
    #[account(address = OPERATOR)]
    pub operator: Signer<'info>,
    #[account(mut, address = CONFIG_ADDRESS)]
    pub config: Box<Account<'info, Config>>,
    /// CHECK: The config's USDC vault; the token program checks the mint.
    #[account(mut, address = config.usdc_vault)]
    pub usdc_vault: UncheckedAccount<'info>,
    #[account(mut, token::mint = config.usdc_mint, token::authority = operator)]
    pub operator_usdc: Box<Account<'info, TokenAccount>>,
    /// The save-fee reservoir: a USDC account of the admin, who keeps the
    /// ledger's SOL topped up from it.
    #[account(mut, token::mint = config.usdc_mint, token::authority = config.admin)]
    pub reservoir_usdc: Box<Account<'info, TokenAccount>>,
    pub token_program: Program<'info, Token>,
}

/// Pays out everything in the operations bucket (`pending[5]`, 1% of every
/// loss): `RESERVOIR_PERCENT` to the reservoir, the rest to the operator.
pub fn handle_claim_operations(ctx: Context<ClaimOperations>) -> Result<()> {
    let a = ctx.accounts;
    let amount = a.config.pending[5];
    require!(amount > 0, Fault::Amount);
    let reservoir = amount / 100 * RESERVOIR_PERCENT + amount % 100 * RESERVOIR_PERCENT / 100;
    a.config.pending[5] = 0;
    let (vault, token_program) = (a.usdc_vault.to_account_info(), a.token_program.to_account_info());
    pay_usdc(&a.config, &vault, &a.operator_usdc.to_account_info(), &token_program, amount - reservoir)?;
    pay_usdc(&a.config, &vault, &a.reservoir_usdc.to_account_info(), &token_program, reservoir)
}

// ----- convert_operations (Magic Action target of a ledger save) -----

/// Account order is mirrored by `er::convert_metas`.
#[derive(Accounts)]
pub struct ConvertOperations<'info> {
    #[account(mut, address = CONFIG_ADDRESS)]
    pub config: Box<Account<'info, Config>>,
    /// CHECK: The saved ledger, as in `ApplyLedger`; checked in the handler.
    #[account(address = LEDGER_ADDRESS, constraint = ledger.owner == &DLP || ledger.owner == &crate::ID @ Fault::Snapshot)]
    pub ledger: UncheckedAccount<'info>,
    /// CHECK: The SOL reserve the conversion buys from (program-owned, debited
    /// directly). Devnet stand-in for the exchange.
    #[account(mut, address = config.sol_vault, owner = crate::ID)]
    pub sol_vault: UncheckedAccount<'info>,
    /// CHECK: Receives lamports only.
    #[account(mut, address = OPERATOR)]
    pub operator: UncheckedAccount<'info>,
    /// CHECK: Receives lamports only.
    #[account(mut, address = RESERVOIR_ADDRESS)]
    pub reservoir: UncheckedAccount<'info>,
    /// CHECK: Fixed address. The save's last action also shows the index the
    /// save's losses raised on the mint.
    #[account(mut, address = USDPR_MINT)]
    pub usdp_mint: UncheckedAccount<'info>,
    /// CHECK: Fixed address.
    #[account(address = TOKEN_2022)]
    pub token_2022: UncheckedAccount<'info>,
}

/// The one action of a save. Brings the pool's totals over from the saved
/// ledger (`logic::sync_pool`) and writes the USDPR index to the mint. Then
/// sells the operations bucket (`pending[5]`, 1% of every loss) for SOL at the
/// price the last save wrote into the ledger, and pays `RESERVOIR_PERCENT` of
/// the SOL to the reservoir and the rest to the operator. It runs as an action
/// of a commit, so anything that leaves nothing to do returns Ok.
pub fn handle_convert_operations(ctx: Context<ConvertOperations>) -> Result<()> {
    // Remaining accounts (escrow accounts appended by the DLP) are ignored.
    let a = ctx.accounts;
    let (sol_price, saved_at) = {
        let data = a.ledger.try_borrow_data()?;
        let size = 8 + std::mem::size_of::<Ledger>();
        require!(data.len() >= size && data[..8] == *Ledger::DISCRIMINATOR, Fault::Snapshot);
        let ledger: &Ledger = bytemuck::try_from_bytes(&data[8..size]).map_err(|_| Fault::Snapshot)?;
        // The pool's books are on the rollup: the saved copy brings the new
        // bucket amounts and the USDPR index over.
        logic::sync_pool(&mut a.config, ledger)?;
        (ledger.sol_price, ledger.saved_at)
    };
    // Wallets scale every USDPR balance by the index: show the new one.
    raise_multiplier(&a.config, &a.usdp_mint.to_account_info(), &a.token_2022.to_account_info(), a.config.usdp_index)?;
    // Mainnet sells nothing here: the costs stay on the rollup, where they pay
    // whoever sells the Reserve SOL (`sell_sol`). What follows is the devnet
    // stand-in for an exchange, which bucket 5 no longer feeds either.
    if cfg!(feature = "mainnet") {
        return Ok(());
    }
    let age = Clock::get()?.unix_timestamp - saved_at;
    if !(-CONVERT_PRICE_SECONDS..=CONVERT_PRICE_SECONDS).contains(&age) {
        return Ok(());
    }
    let vault = a.sol_vault.to_account_info();
    let spare = vault.lamports().saturating_sub(Rent::get()?.minimum_balance(vault.data_len()));
    let Some(c) = logic::conversion(a.config.pending[5], a.config.amm_sol.min(spare), sol_price)? else {
        return Ok(());
    };
    let (operator, reservoir) = (a.operator.to_account_info(), a.reservoir.to_account_info());
    if !sol_payable(&operator, c.operator)? || !sol_payable(&reservoir, c.reservoir)? {
        return Ok(());
    }
    a.config.pending[5] = logic::sub(a.config.pending[5], c.usd)?;
    a.config.amm_usd = logic::add(a.config.amm_usd, c.usd)?;
    a.config.amm_sol = logic::sub(a.config.amm_sol, c.operator + c.reservoir)?;
    pay_sol(&vault, &operator, c.operator)?;
    pay_sol(&vault, &reservoir, c.reservoir)?;
    emit!(OperationsConverted { usd: c.usd, sol_price, operator: c.operator, reservoir: c.reservoir });
    Ok(())
}

// ----- fill_ledger -----

/// Accounts of MagicBlock's delegated-lamports transfer, in its order, with
/// the reservoir as payer and the ledger as destination. Its program checks
/// every derived address.
#[derive(Accounts)]
pub struct FillLedger<'info> {
    /// CHECK: The reservoir: a system-owned PDA that signs as the payer.
    #[account(mut, seeds = [b"reservoir"], bump)]
    pub reservoir: UncheckedAccount<'info>,
    /// CHECK: MagicBlock's rent PDA.
    #[account(mut)]
    pub rent_pda: UncheckedAccount<'info>,
    /// CHECK: This transfer's lamports PDA (`["lamports", reservoir, ledger, salt]`).
    #[account(mut)]
    pub lamports_pda: UncheckedAccount<'info>,
    /// CHECK: Fixed address.
    #[account(address = LAMPORTS_PROGRAM)]
    pub lamports_program: UncheckedAccount<'info>,
    /// CHECK: Delegation buffer of the lamports PDA.
    #[account(mut)]
    pub buffer: UncheckedAccount<'info>,
    /// CHECK: Delegation record of the lamports PDA.
    #[account(mut)]
    pub delegation_record: UncheckedAccount<'info>,
    /// CHECK: Delegation metadata of the lamports PDA.
    #[account(mut)]
    pub delegation_metadata: UncheckedAccount<'info>,
    /// CHECK: Fixed address.
    #[account(address = DLP)]
    pub delegation_program: UncheckedAccount<'info>,
    pub system_program: Program<'info, System>,
    /// CHECK: The delegated ledger.
    #[account(mut, address = LEDGER_ADDRESS, owner = DLP)]
    pub ledger: UncheckedAccount<'info>,
    /// CHECK: The ledger's delegation record.
    pub ledger_delegation_record: UncheckedAccount<'info>,
}

pub fn handle_fill_ledger(ctx: Context<FillLedger>, salt: [u8; 32]) -> Result<()> {
    use anchor_lang::solana_program::instruction::{AccountMeta, Instruction};
    use anchor_lang::solana_program::program::invoke_signed;
    let bump = [ctx.bumps.reservoir];
    let a = ctx.accounts;
    let lamports = a.reservoir.lamports().saturating_sub(RESERVOIR_FLOOR);
    if lamports < FILL_MIN_LAMPORTS {
        return Ok(());
    }
    let mut data = Vec::with_capacity(41);
    data.push(20);
    data.extend_from_slice(&lamports.to_le_bytes());
    data.extend_from_slice(&salt);
    let infos = [
        (a.reservoir.to_account_info(), true),
        (a.rent_pda.to_account_info(), true),
        (a.lamports_pda.to_account_info(), true),
        (a.lamports_program.to_account_info(), false),
        (a.buffer.to_account_info(), true),
        (a.delegation_record.to_account_info(), true),
        (a.delegation_metadata.to_account_info(), true),
        (a.delegation_program.to_account_info(), false),
        (a.system_program.to_account_info(), false),
        (a.ledger.to_account_info(), true),
        (a.ledger_delegation_record.to_account_info(), false),
    ];
    let accounts = infos
        .iter()
        .enumerate()
        .map(|(i, (info, writable))| AccountMeta { pubkey: info.key(), is_signer: i == 0, is_writable: *writable })
        .collect();
    let infos: Vec<AccountInfo> = infos.into_iter().map(|(info, _)| info).collect();
    invoke_signed(&Instruction { program_id: LAMPORTS_PROGRAM, accounts, data }, &infos, &[&[b"reservoir", &bump]])?;
    emit!(LedgerFilled { lamports });
    Ok(())
}

// ----- fund_reserve (devnet stand-in for the exchange) -----

#[cfg(not(feature = "mainnet"))]
#[derive(Accounts)]
pub struct FundReserve<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    #[account(mut, address = CONFIG_ADDRESS)]
    pub config: Box<Account<'info, Config>>,
    /// CHECK: The config's SOL vault.
    #[account(mut, address = config.sol_vault)]
    pub sol_vault: UncheckedAccount<'info>,
    pub system_program: Program<'info, System>,
}

#[cfg(not(feature = "mainnet"))]
pub fn handle_fund_reserve(ctx: Context<FundReserve>, lamports: u64) -> Result<()> {
    require!(lamports > 0, Fault::Amount);
    let a = ctx.accounts;
    a.config.amm_sol = logic::add(a.config.amm_sol, lamports)?;
    system_transfer(&a.payer.to_account_info(), &a.sol_vault.to_account_info(), lamports)
}

// ----- rebalance_amm (devnet fixture) -----

#[cfg(not(feature = "mainnet"))]
#[derive(Accounts)]
pub struct RebalanceAmm<'info> {
    #[account(mut)]
    pub admin: Signer<'info>,
    #[account(mut, address = CONFIG_ADDRESS, has_one = admin)]
    pub config: Box<Account<'info, Config>>,
    #[account(mut, address = config.usdc_mint)]
    pub usdc_mint: Box<Account<'info, Mint>>,
    /// CHECK: The config's USDC vault; the token program checks the mint.
    #[account(mut, address = config.usdc_vault)]
    pub usdc_vault: UncheckedAccount<'info>,
    /// CHECK: The config's SOL vault (program-owned, debited directly).
    #[account(mut, address = config.sol_vault, owner = crate::ID)]
    pub sol_vault: UncheckedAccount<'info>,
    pub token_program: Program<'info, Token>,
}

/// Mints `add_usd` test USDC into the AMM's USD reserve and moves
/// `remove_sol` lamports of its SOL reserve to the admin.
#[cfg(not(feature = "mainnet"))]
pub fn handle_rebalance_amm(ctx: Context<RebalanceAmm>, add_usd: u64, remove_sol: u64) -> Result<()> {
    require!(add_usd > 0 || remove_sol > 0, Fault::Amount);
    let a = ctx.accounts;
    a.config.amm_usd = logic::add(a.config.amm_usd, add_usd)?;
    a.config.amm_sol = logic::sub(a.config.amm_sol, remove_sol)?;
    if add_usd > 0 {
        let bump = [a.config.bump];
        let seeds: &[&[u8]] = &[CONFIG_SEED, &bump];
        let accounts = MintTo {
            mint: a.usdc_mint.to_account_info(),
            to: a.usdc_vault.to_account_info(),
            authority: a.config.to_account_info(),
        };
        token::mint_to(CpiContext::new_with_signer(a.token_program.key(), accounts, &[seeds]), add_usd)?;
    }
    pay_sol(&a.sol_vault.to_account_info(), &a.admin.to_account_info(), remove_sol)
}
