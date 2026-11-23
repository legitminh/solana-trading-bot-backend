//! Agent vault: a per-(owner, agent) SOL vault that a backend trading agent may
//! spend from, within limits the owner sets and can change or revoke at any time.
//!
//! - The owner (a Phantom wallet) creates the vault, deposits, configures the
//!   interval and per-trade cap, starts/pauses it, withdraws, and closes it.
//! - The agent (an ed25519 key held by the backend) can only call `trade`, and
//!   only when the vault is active, the interval has elapsed and the amount is
//!   under the cap. It can never move funds anywhere but into the vault's own
//!   USDC account.
//! - On devnet/localnet `trade` is a mock swap: lamports go to the config PDA at
//!   an admin-set price and mock USDC is minted into the vault. A mainnet route
//!   (Jupiter CPI) is not implemented yet and is rejected.

use anchor_lang::prelude::*;
use anchor_lang::system_program;
use anchor_spl::associated_token::AssociatedToken;
use anchor_spl::token::{self, CloseAccount, Mint, MintTo, Token, TokenAccount, Transfer};

declare_id!("6SduG7xMxjzcBX9GWfpnF2Cfq1nBJpygsKRTCqTqP7Gu");

pub const CONFIG_SEED: &[u8] = b"config";
pub const MOCK_USDC_SEED: &[u8] = b"mock_usdc";
pub const VAULT_SEED: &[u8] = b"vault";

/// Shortest interval an owner may set between agent trades.
pub const MIN_INTERVAL_SECS: u64 = 10;
/// Hard ceiling for now: an agent buys at most 1 USDC per interval.
pub const MAX_USDC_PER_TRADE: u64 = 1_000_000;
pub const USDC_DECIMALS: u8 = 6;
const LAMPORTS_PER_SOL: u128 = 1_000_000_000;

#[program]
pub mod agent_vault {
    use super::*;

    /// One-time setup by the platform admin. Creates the config PDA and the mock
    /// USDC mint (mint authority = config PDA).
    pub fn init_config(ctx: Context<InitConfig>, price_usdc_per_sol: u64) -> Result<()> {
        require!(price_usdc_per_sol > 0, VaultError::InvalidPrice);
        let config = &mut ctx.accounts.config;
        config.admin = ctx.accounts.admin.key();
        config.usdc_mint = ctx.accounts.mock_usdc.key();
        config.price_usdc_per_sol = price_usdc_per_sol;
        config.mock = true;
        config.bump = ctx.bumps.config;
        Ok(())
    }

    /// Admin updates the mock swap price (USDC base units per 1 SOL).
    pub fn set_price(ctx: Context<AdminOnly>, price_usdc_per_sol: u64) -> Result<()> {
        require!(price_usdc_per_sol > 0, VaultError::InvalidPrice);
        ctx.accounts.config.price_usdc_per_sol = price_usdc_per_sol;
        Ok(())
    }

    pub fn create_vault(ctx: Context<CreateVault>, interval_secs: u64, max_usdc_per_trade: u64) -> Result<()> {
        validate_limits(interval_secs, max_usdc_per_trade)?;
        let vault = &mut ctx.accounts.vault;
        vault.owner = ctx.accounts.owner.key();
        vault.agent = ctx.accounts.agent.key();
        vault.interval_secs = interval_secs;
        vault.max_usdc_per_trade = max_usdc_per_trade;
        vault.active = false;
        vault.last_trade_ts = 0;
        vault.total_lamports_spent = 0;
        vault.total_usdc_bought = 0;
        vault.trades = 0;
        vault.bump = ctx.bumps.vault;
        emit!(VaultCreated { vault: vault.key(), owner: vault.owner, agent: vault.agent });
        Ok(())
    }

    pub fn deposit(ctx: Context<Deposit>, lamports: u64) -> Result<()> {
        require!(lamports > 0, VaultError::ZeroAmount);
        system_program::transfer(
            CpiContext::new(
                ctx.accounts.system_program.to_account_info(),
                system_program::Transfer {
                    from: ctx.accounts.owner.to_account_info(),
                    to: ctx.accounts.vault.to_account_info(),
                },
            ),
            lamports,
        )?;
        emit!(Deposited { vault: ctx.accounts.vault.key(), lamports });
        Ok(())
    }

    /// Owner sets the interval, per-trade cap and whether the agent may trade.
    pub fn configure(ctx: Context<OwnerVault>, interval_secs: u64, max_usdc_per_trade: u64, active: bool) -> Result<()> {
        validate_limits(interval_secs, max_usdc_per_trade)?;
        let vault = &mut ctx.accounts.vault;
        vault.interval_secs = interval_secs;
        vault.max_usdc_per_trade = max_usdc_per_trade;
        vault.active = active;
        emit!(Configured { vault: vault.key(), interval_secs, max_usdc_per_trade, active });
        Ok(())
    }

    /// Called by the agent key. Buys `usdc_amount` (base units) of USDC with the
    /// vault's SOL.
    pub fn trade(ctx: Context<Trade>, usdc_amount: u64) -> Result<()> {
        let config = &ctx.accounts.config;
        require!(config.mock, VaultError::SwapRouteNotImplemented);

        let now = Clock::get()?.unix_timestamp;
        let vault = &ctx.accounts.vault;
        require!(vault.active, VaultError::VaultInactive);
        require!(usdc_amount > 0, VaultError::ZeroAmount);
        require!(usdc_amount <= vault.max_usdc_per_trade, VaultError::OverTradeCap);
        if vault.last_trade_ts != 0 {
            let elapsed = now.saturating_sub(vault.last_trade_ts);
            require!(elapsed >= vault.interval_secs as i64, VaultError::TooSoon);
        }

        // lamports = ceil(usdc_amount * 1e9 / price)
        let price = config.price_usdc_per_sol as u128;
        let lamports_u128 = ((usdc_amount as u128) * LAMPORTS_PER_SOL + price - 1) / price;
        let lamports = u64::try_from(lamports_u128).map_err(|_| VaultError::MathOverflow)?;

        let vault_info = ctx.accounts.vault.to_account_info();
        let rent_floor = Rent::get()?.minimum_balance(vault_info.data_len());
        let available = vault_info.lamports().saturating_sub(rent_floor);
        require!(lamports <= available, VaultError::InsufficientFunds);

        let config_bump = [ctx.accounts.config.bump];
        let signer: &[&[&[u8]]] = &[&[CONFIG_SEED, &config_bump]];
        token::mint_to(
            CpiContext::new_with_signer(
                ctx.accounts.token_program.to_account_info(),
                MintTo {
                    mint: ctx.accounts.usdc_mint.to_account_info(),
                    to: ctx.accounts.vault_usdc.to_account_info(),
                    authority: ctx.accounts.config.to_account_info(),
                },
                signer,
            ),
            usdc_amount,
        )?;

        // Move lamports after the CPI: the runtime rejects a CPI whose accounts
        // were rebalanced beforehand. Both accounts are program-owned.
        **vault_info.try_borrow_mut_lamports()? -= lamports;
        **ctx.accounts.config.to_account_info().try_borrow_mut_lamports()? += lamports;

        let vault = &mut ctx.accounts.vault;
        vault.last_trade_ts = now;
        vault.trades = vault.trades.checked_add(1).ok_or(VaultError::MathOverflow)?;
        vault.total_lamports_spent = vault.total_lamports_spent.checked_add(lamports).ok_or(VaultError::MathOverflow)?;
        vault.total_usdc_bought = vault.total_usdc_bought.checked_add(usdc_amount).ok_or(VaultError::MathOverflow)?;
        emit!(Traded { vault: vault.key(), agent: vault.agent, lamports, usdc_amount, ts: now });
        Ok(())
    }

    /// Owner withdraws SOL, leaving the rent-exempt minimum.
    pub fn withdraw(ctx: Context<OwnerVault>, lamports: u64) -> Result<()> {
        require!(lamports > 0, VaultError::ZeroAmount);
        let vault_info = ctx.accounts.vault.to_account_info();
        let rent_floor = Rent::get()?.minimum_balance(vault_info.data_len());
        require!(lamports <= vault_info.lamports().saturating_sub(rent_floor), VaultError::InsufficientFunds);
        **vault_info.try_borrow_mut_lamports()? -= lamports;
        **ctx.accounts.owner.to_account_info().try_borrow_mut_lamports()? += lamports;
        Ok(())
    }

    /// Owner closes the vault: all USDC to the owner's token account, the vault's
    /// token account closed, and every lamport returned.
    pub fn close_vault(ctx: Context<CloseVault>) -> Result<()> {
        let owner_key = ctx.accounts.owner.key();
        let agent_key = ctx.accounts.vault.agent;
        let bump = [ctx.accounts.vault.bump];
        let seeds: &[&[u8]] = &[VAULT_SEED, owner_key.as_ref(), agent_key.as_ref(), &bump];
        let signer = &[seeds];

        let balance = ctx.accounts.vault_usdc.amount;
        if balance > 0 {
            token::transfer(
                CpiContext::new_with_signer(
                    ctx.accounts.token_program.to_account_info(),
                    Transfer {
                        from: ctx.accounts.vault_usdc.to_account_info(),
                        to: ctx.accounts.owner_usdc.to_account_info(),
                        authority: ctx.accounts.vault.to_account_info(),
                    },
                    signer,
                ),
                balance,
            )?;
        }
        token::close_account(CpiContext::new_with_signer(
            ctx.accounts.token_program.to_account_info(),
            CloseAccount {
                account: ctx.accounts.vault_usdc.to_account_info(),
                destination: ctx.accounts.owner.to_account_info(),
                authority: ctx.accounts.vault.to_account_info(),
            },
            signer,
        ))?;
        emit!(VaultClosed { vault: ctx.accounts.vault.key(), usdc_returned: balance });
        Ok(())
    }
}

fn validate_limits(interval_secs: u64, max_usdc_per_trade: u64) -> Result<()> {
    require!(interval_secs >= MIN_INTERVAL_SECS, VaultError::IntervalTooShort);
    require!(max_usdc_per_trade > 0 && max_usdc_per_trade <= MAX_USDC_PER_TRADE, VaultError::OverTradeCap);
    Ok(())
}

#[account]
#[derive(InitSpace)]
pub struct Config {
    pub admin: Pubkey,
    pub usdc_mint: Pubkey,
    /// USDC base units (6 decimals) per 1 SOL.
    pub price_usdc_per_sol: u64,
    pub mock: bool,
    pub bump: u8,
}

#[account]
#[derive(InitSpace)]
pub struct Vault {
    pub owner: Pubkey,
    pub agent: Pubkey,
    pub interval_secs: u64,
    pub max_usdc_per_trade: u64,
    pub active: bool,
    pub last_trade_ts: i64,
    pub total_lamports_spent: u64,
    pub total_usdc_bought: u64,
    pub trades: u64,
    pub bump: u8,
}

#[derive(Accounts)]
pub struct InitConfig<'info> {
    #[account(mut)]
    pub admin: Signer<'info>,
    #[account(init, payer = admin, space = 8 + Config::INIT_SPACE, seeds = [CONFIG_SEED], bump)]
    pub config: Account<'info, Config>,
    #[account(init, payer = admin, seeds = [MOCK_USDC_SEED], bump, mint::decimals = USDC_DECIMALS, mint::authority = config)]
    pub mock_usdc: Account<'info, Mint>,
    pub token_program: Program<'info, Token>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct AdminOnly<'info> {
    pub admin: Signer<'info>,
    #[account(mut, seeds = [CONFIG_SEED], bump = config.bump, has_one = admin)]
    pub config: Account<'info, Config>,
}

#[derive(Accounts)]
pub struct CreateVault<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,
    /// CHECK: only the agent's public key is recorded; it signs later trades.
    pub agent: UncheckedAccount<'info>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Account<'info, Config>,
    #[account(address = config.usdc_mint)]
    pub usdc_mint: Account<'info, Mint>,
    #[account(
        init, payer = owner, space = 8 + Vault::INIT_SPACE,
        seeds = [VAULT_SEED, owner.key().as_ref(), agent.key().as_ref()], bump
    )]
    pub vault: Account<'info, Vault>,
    #[account(init, payer = owner, associated_token::mint = usdc_mint, associated_token::authority = vault)]
    pub vault_usdc: Account<'info, TokenAccount>,
    pub token_program: Program<'info, Token>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct Deposit<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,
    #[account(mut, seeds = [VAULT_SEED, owner.key().as_ref(), vault.agent.as_ref()], bump = vault.bump, has_one = owner)]
    pub vault: Account<'info, Vault>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct OwnerVault<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,
    #[account(mut, seeds = [VAULT_SEED, owner.key().as_ref(), vault.agent.as_ref()], bump = vault.bump, has_one = owner)]
    pub vault: Account<'info, Vault>,
}

#[derive(Accounts)]
pub struct Trade<'info> {
    pub agent: Signer<'info>,
    #[account(mut, seeds = [VAULT_SEED, vault.owner.as_ref(), agent.key().as_ref()], bump = vault.bump, has_one = agent)]
    pub vault: Account<'info, Vault>,
    #[account(mut, seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Account<'info, Config>,
    #[account(mut, address = config.usdc_mint)]
    pub usdc_mint: Account<'info, Mint>,
    #[account(mut, associated_token::mint = usdc_mint, associated_token::authority = vault)]
    pub vault_usdc: Account<'info, TokenAccount>,
    pub token_program: Program<'info, Token>,
}

#[derive(Accounts)]
pub struct CloseVault<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,
    #[account(
        mut, close = owner,
        seeds = [VAULT_SEED, owner.key().as_ref(), vault.agent.as_ref()], bump = vault.bump, has_one = owner
    )]
    pub vault: Account<'info, Vault>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Account<'info, Config>,
    #[account(address = config.usdc_mint)]
    pub usdc_mint: Account<'info, Mint>,
    #[account(mut, associated_token::mint = usdc_mint, associated_token::authority = vault)]
    pub vault_usdc: Account<'info, TokenAccount>,
    #[account(init_if_needed, payer = owner, associated_token::mint = usdc_mint, associated_token::authority = owner)]
    pub owner_usdc: Account<'info, TokenAccount>,
    pub token_program: Program<'info, Token>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
}

#[event]
pub struct VaultCreated { pub vault: Pubkey, pub owner: Pubkey, pub agent: Pubkey }
#[event]
pub struct Deposited { pub vault: Pubkey, pub lamports: u64 }
#[event]
pub struct Configured { pub vault: Pubkey, pub interval_secs: u64, pub max_usdc_per_trade: u64, pub active: bool }
#[event]
pub struct Traded { pub vault: Pubkey, pub agent: Pubkey, pub lamports: u64, pub usdc_amount: u64, pub ts: i64 }
#[event]
pub struct VaultClosed { pub vault: Pubkey, pub usdc_returned: u64 }

#[error_code]
pub enum VaultError {
    #[msg("Interval is shorter than the minimum")]
    IntervalTooShort,
    #[msg("Amount exceeds the per-trade cap")]
    OverTradeCap,
    #[msg("Amount must be greater than zero")]
    ZeroAmount,
    #[msg("Vault is paused")]
    VaultInactive,
    #[msg("Trade interval has not elapsed")]
    TooSoon,
    #[msg("Vault does not hold enough SOL")]
    InsufficientFunds,
    #[msg("Price must be greater than zero")]
    InvalidPrice,
    #[msg("Arithmetic overflow")]
    MathOverflow,
    #[msg("Only the devnet mock swap is implemented")]
    SwapRouteNotImplemented,
}
