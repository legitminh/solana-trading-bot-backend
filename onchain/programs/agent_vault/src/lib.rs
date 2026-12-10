//! Agent vault: a per-(owner, agent) vault that a backend trading agent may
//! trade from, within limits the owner sets and can change or revoke at any time.
//!
//! - The owner (a Phantom wallet) creates the vault, deposits SOL or USDC,
//!   configures the interval and per-trade cap, starts/pauses it, withdraws any
//!   token, and closes it.
//! - The agent (an ed25519 key held by the backend) can only swap between assets
//!   the vault itself holds. Funds never leave the vault except to its owner.
//! - USDC is the vault's cash. Every swap has the vault's USDC account on one
//!   side: buys spend USDC (at most the cap per trade), sells pay out USDC.
//! - Test networks (`config.mock`): `trade` converts SOL to mock USDC at an
//!   admin-set price, and `swap_mock` buys and sells "mirror" tokens of mainnet
//!   mints at a price the admin co-signs. Mock tokens are minted and burned, so a
//!   mock swap never runs out of liquidity.
//! - Mainnet: `swap_jupiter` lets Jupiter v6 route a swap with the vault as
//!   signer, then checks that only the named source and destination changed, by
//!   no more than the agent asked for.
//! - The admin can pause all agent trading on a network (`set_paused`).

use anchor_lang::prelude::*;
use anchor_lang::solana_program::instruction::{AccountMeta, Instruction};
use anchor_lang::solana_program::program::invoke_signed;
use anchor_lang::system_program;
use anchor_spl::associated_token::AssociatedToken;
use anchor_spl::token::{self, Burn, CloseAccount, Mint, MintTo, Token, TokenAccount, Transfer};
use anchor_spl::token_interface::{self, Mint as AnyMint, TokenAccount as AnyTokenAccount, TokenInterface, TransferChecked};

declare_id!("6SduG7xMxjzcBX9GWfpnF2Cfq1nBJpygsKRTCqTqP7Gu");

pub const CONFIG_SEED: &[u8] = b"config";
pub const MOCK_USDC_SEED: &[u8] = b"mock_usdc";
pub const MIRROR_SEED: &[u8] = b"mirror";
pub const VAULT_SEED: &[u8] = b"vault";

/// Jupiter aggregator v6.
pub const JUPITER_PROGRAM_ID: Pubkey = pubkey!("JUP6LkbZbjS1jKKwapdHNy74zcZ3tLUZoi5QNyVTaV4");
pub const NATIVE_MINT: Pubkey = pubkey!("So11111111111111111111111111111111111111112");
const TOKEN_2022_PROGRAM_ID: Pubkey = pubkey!("TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb");

/// Shortest interval an owner may set between capped agent trades.
pub const MIN_INTERVAL_SECS: u64 = 10;
/// Hard ceiling until the program is audited: an agent spends at most 1 USDC per trade.
pub const MAX_USDC_PER_TRADE: u64 = 1_000_000;
pub const USDC_DECIMALS: u8 = 6;
const LAMPORTS_PER_SOL: u128 = 1_000_000_000;
/// SPL token account: mint (32) then owner (32), 165 bytes in all.
const TOKEN_ACCOUNT_LEN: usize = 165;

#[program]
pub mod agent_vault {
    use super::*;

    /// Test networks: the admin creates the config PDA and a mock USDC mint
    /// (mint authority = config PDA). Swaps are mock swaps.
    pub fn init_config(ctx: Context<InitConfig>, price_usdc_per_sol: u64) -> Result<()> {
        require!(price_usdc_per_sol > 0, VaultError::InvalidPrice);
        let config = &mut ctx.accounts.config;
        config.admin = ctx.accounts.admin.key();
        config.usdc_mint = ctx.accounts.mock_usdc.key();
        config.price_usdc_per_sol = price_usdc_per_sol;
        config.mock = true;
        config.paused = false;
        config.bump = ctx.bumps.config;
        Ok(())
    }

    /// Mainnet: the admin creates the config PDA around the real USDC mint.
    /// Swaps go through Jupiter; the SOL price only caps SOL→USDC conversions.
    pub fn init_live_config(ctx: Context<InitLiveConfig>, price_usdc_per_sol: u64) -> Result<()> {
        require!(price_usdc_per_sol > 0, VaultError::InvalidPrice);
        let config = &mut ctx.accounts.config;
        config.admin = ctx.accounts.admin.key();
        config.usdc_mint = ctx.accounts.usdc_mint.key();
        config.price_usdc_per_sol = price_usdc_per_sol;
        config.mock = false;
        config.paused = false;
        config.bump = ctx.bumps.config;
        Ok(())
    }

    /// Admin updates the SOL price (USDC base units per 1 SOL).
    pub fn set_price(ctx: Context<AdminOnly>, price_usdc_per_sol: u64) -> Result<()> {
        require!(price_usdc_per_sol > 0, VaultError::InvalidPrice);
        ctx.accounts.config.price_usdc_per_sol = price_usdc_per_sol;
        Ok(())
    }

    /// Admin stops (or resumes) every agent trade on this network. Owners can
    /// still deposit, withdraw and close while paused.
    pub fn set_paused(ctx: Context<AdminOnly>, paused: bool) -> Result<()> {
        ctx.accounts.config.paused = paused;
        emit!(PausedSet { paused });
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
        vault.total_usdc_spent = 0;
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

    /// Test networks, signed by the owner: pays `lamports` of the owner's own SOL
    /// to the config and mints mock USDC into the vault at the config price, so a
    /// test vault can hold cash for copy trading. Mainnet vaults take real USDC.
    pub fn buy_test_usdc(ctx: Context<BuyTestUsdc>, lamports: u64) -> Result<()> {
        let config = &ctx.accounts.config;
        require!(config.mock, VaultError::SwapRouteNotImplemented);
        require!(lamports > 0, VaultError::ZeroAmount);
        let usdc_amount = u64::try_from((lamports as u128) * (config.price_usdc_per_sol as u128) / LAMPORTS_PER_SOL).map_err(|_| VaultError::MathOverflow)?;
        require!(usdc_amount > 0, VaultError::ZeroAmount);
        system_program::transfer(
            CpiContext::new(ctx.accounts.system_program.to_account_info(), system_program::Transfer {
                from: ctx.accounts.owner.to_account_info(),
                to: ctx.accounts.config.to_account_info(),
            }),
            lamports,
        )?;
        let config_bump = [config.bump];
        token::mint_to(
            CpiContext::new_with_signer(ctx.accounts.token_program.to_account_info(), MintTo {
                mint: ctx.accounts.usdc_mint.to_account_info(),
                to: ctx.accounts.vault_usdc.to_account_info(),
                authority: ctx.accounts.config.to_account_info(),
            }, &[&[CONFIG_SEED, &config_bump]]),
            usdc_amount,
        )?;
        emit!(TestUsdcBought { vault: ctx.accounts.vault.key(), lamports, usdc_amount });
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

    /// Test networks, called by the agent: buys `usdc_amount` (base units) of
    /// mock USDC with the vault's SOL at the config price.
    pub fn trade(ctx: Context<Trade>, usdc_amount: u64) -> Result<()> {
        let config = &ctx.accounts.config;
        require!(config.mock, VaultError::SwapRouteNotImplemented);
        require!(!config.paused, VaultError::TradingPaused);

        let now = Clock::get()?.unix_timestamp;
        require!(usdc_amount > 0, VaultError::ZeroAmount);
        check_capped_trade(&ctx.accounts.vault, usdc_amount, now)?;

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

    /// Test networks, signed by the agent and the admin: buys (`side` 0) or sells
    /// (`side` 1) the mirror token of `mainnet_mint`. The admin supplies
    /// `amount_out` from the live mainnet price. Buys burn mock USDC and mint the
    /// mirror token; sells do the reverse.
    pub fn swap_mock(ctx: Context<SwapMock>, side: u8, mainnet_mint: Pubkey, decimals: u8, amount_in: u64, amount_out: u64) -> Result<()> {
        let config = &ctx.accounts.config;
        require!(config.mock, VaultError::SwapRouteNotImplemented);
        require!(!config.paused, VaultError::TradingPaused);
        require!(amount_in > 0 && amount_out > 0, VaultError::ZeroAmount);
        require!(ctx.accounts.mirror_mint.decimals == decimals, VaultError::MirrorDecimals);
        let now = Clock::get()?.unix_timestamp;

        let owner_key = ctx.accounts.vault.owner;
        let agent_key = ctx.accounts.vault.agent;
        let vault_bump = [ctx.accounts.vault.bump];
        let vault_seeds: &[&[u8]] = &[VAULT_SEED, owner_key.as_ref(), agent_key.as_ref(), &vault_bump];
        let config_bump = [config.bump];
        let config_seeds: &[&[u8]] = &[CONFIG_SEED, &config_bump];
        let tp = ctx.accounts.token_program.to_account_info();
        let vault_info = ctx.accounts.vault.to_account_info();
        let config_info = ctx.accounts.config.to_account_info();

        let buy = match side {
            0 => true,
            1 => false,
            _ => return err!(VaultError::InvalidSide),
        };
        let (burn_mint, burn_from, mint_mint, mint_to) = if buy {
            check_capped_trade(&ctx.accounts.vault, amount_in, now)?;
            (&ctx.accounts.usdc_mint, &ctx.accounts.vault_usdc, &ctx.accounts.mirror_mint, &ctx.accounts.vault_mirror)
        } else {
            (&ctx.accounts.mirror_mint, &ctx.accounts.vault_mirror, &ctx.accounts.usdc_mint, &ctx.accounts.vault_usdc)
        };
        require!(burn_from.amount >= amount_in, VaultError::InsufficientFunds);
        token::burn(
            CpiContext::new_with_signer(tp.clone(), Burn { mint: burn_mint.to_account_info(), from: burn_from.to_account_info(), authority: vault_info }, &[vault_seeds]),
            amount_in,
        )?;
        token::mint_to(
            CpiContext::new_with_signer(tp, MintTo { mint: mint_mint.to_account_info(), to: mint_to.to_account_info(), authority: config_info }, &[config_seeds]),
            amount_out,
        )?;

        let vault = &mut ctx.accounts.vault;
        vault.trades = vault.trades.checked_add(1).ok_or(VaultError::MathOverflow)?;
        if buy {
            vault.last_trade_ts = now;
            vault.total_usdc_spent = vault.total_usdc_spent.checked_add(amount_in).ok_or(VaultError::MathOverflow)?;
        } else {
            vault.total_usdc_bought = vault.total_usdc_bought.checked_add(amount_out).ok_or(VaultError::MathOverflow)?;
        }
        emit!(Swapped { vault: vault.key(), input_mint: burn_mint.key(), output_mint: mint_mint.key(), amount_in, amount_out, mainnet_mint, ts: now });
        Ok(())
    }

    /// Called by the agent: moves vault SOL into the vault's own wrapped-SOL
    /// account, so Jupiter can convert it to USDC. The SOL stays in the vault.
    pub fn wrap_sol(ctx: Context<WrapSol>, lamports: u64) -> Result<()> {
        require!(!ctx.accounts.config.paused, VaultError::TradingPaused);
        require!(lamports > 0, VaultError::ZeroAmount);
        let vault_info = ctx.accounts.vault.to_account_info();
        let rent_floor = Rent::get()?.minimum_balance(vault_info.data_len());
        require!(lamports <= vault_info.lamports().saturating_sub(rent_floor), VaultError::InsufficientFunds);
        **vault_info.try_borrow_mut_lamports()? -= lamports;
        **ctx.accounts.vault_wsol.to_account_info().try_borrow_mut_lamports()? += lamports;
        // SyncNative with the vault as an extra (ignored) account: the runtime checks
        // that lamports balance across a CPI's accounts, so both sides of the move ride along.
        let wsol_info = ctx.accounts.vault_wsol.to_account_info();
        let ix = Instruction {
            program_id: token::ID,
            accounts: vec![AccountMeta::new(wsol_info.key(), false), AccountMeta::new(vault_info.key(), false)],
            data: vec![17], // SyncNative
        };
        anchor_lang::solana_program::program::invoke(&ix, &[wsol_info, vault_info, ctx.accounts.token_program.to_account_info()])?;
        Ok(())
    }

    /// Mainnet, called by the agent: swaps `amount_in` of `source` for at least
    /// `min_out` of `destination` through Jupiter v6, with the vault signing.
    /// `remaining_accounts` and `data` are the route from Jupiter's
    /// swap-instructions API, built with the vault as the user.
    pub fn swap_jupiter<'info>(ctx: Context<'_, '_, '_, 'info, SwapJupiter<'info>>, amount_in: u64, min_out: u64, data: Vec<u8>) -> Result<()> {
        let config = &ctx.accounts.config;
        require!(!config.mock, VaultError::LiveSwapOnly);
        require!(!config.paused, VaultError::TradingPaused);
        require!(amount_in > 0 && min_out > 0, VaultError::ZeroAmount);
        let now = Clock::get()?.unix_timestamp;

        let vault_key = ctx.accounts.vault.key();
        let source_key = ctx.accounts.source.key();
        let destination_key = ctx.accounts.destination.key();
        let (in_mint, out_mint) = (ctx.accounts.source.mint, ctx.accounts.destination.mint);
        require!(source_key != destination_key && in_mint != out_mint, VaultError::SameAsset);
        // USDC on exactly one side: buys spend it, sells and SOL conversions pay it out.
        require!((in_mint == config.usdc_mint) != (out_mint == config.usdc_mint), VaultError::NotAgainstUsdc);

        // Spending cash or SOL is capped and spaced out; selling a position back to USDC is not.
        let spend_usdc = if in_mint == config.usdc_mint {
            Some(amount_in)
        } else if in_mint == NATIVE_MINT {
            Some(u64::try_from((amount_in as u128) * (config.price_usdc_per_sol as u128) / LAMPORTS_PER_SOL).map_err(|_| VaultError::MathOverflow)?)
        } else {
            None
        };
        if let Some(usdc) = spend_usdc {
            check_capped_trade(&ctx.accounts.vault, usdc, now)?;
        }

        // The route may only write to the two vault token accounts named above.
        // `is_writable` is the transaction-wide flag, so a vault token account that is
        // writable anywhere in the transaction counts as writable here.
        for acc in ctx.remaining_accounts.iter() {
            if acc.is_writable && acc.key() != vault_key && acc.key() != source_key && acc.key() != destination_key && vault_token_account(acc, &vault_key) {
                return err!(VaultError::RouteTouchesVault);
            }
        }

        let source_before = ctx.accounts.source.amount;
        let destination_before = ctx.accounts.destination.amount;
        let vault_lamports_before = ctx.accounts.vault.to_account_info().lamports();

        let ix = Instruction {
            program_id: JUPITER_PROGRAM_ID,
            accounts: ctx.remaining_accounts.iter()
                // The vault signs as the swap's user but is always read-only to the route.
                .map(|a| if a.key() == vault_key {
                    AccountMeta::new_readonly(vault_key, true)
                } else {
                    AccountMeta { pubkey: a.key(), is_signer: a.is_signer, is_writable: a.is_writable }
                })
                .collect(),
            data,
        };
        let owner_key = ctx.accounts.vault.owner;
        let agent_key = ctx.accounts.vault.agent;
        let vault_bump = [ctx.accounts.vault.bump];
        let vault_seeds: &[&[u8]] = &[VAULT_SEED, owner_key.as_ref(), agent_key.as_ref(), &vault_bump];
        let mut infos = ctx.remaining_accounts.to_vec();
        infos.push(ctx.accounts.jupiter_program.to_account_info());
        invoke_signed(&ix, &infos, &[vault_seeds])?;

        ctx.accounts.source.reload()?;
        ctx.accounts.destination.reload()?;
        let spent = source_before.checked_sub(ctx.accounts.source.amount).ok_or(VaultError::SwapOverspent)?;
        let received = ctx.accounts.destination.amount.checked_sub(destination_before).ok_or(VaultError::SwapUnderdelivered)?;
        require!(spent <= amount_in, VaultError::SwapOverspent);
        require!(received >= min_out, VaultError::SwapUnderdelivered);
        require!(ctx.accounts.vault.to_account_info().lamports() == vault_lamports_before, VaultError::RouteTouchesVault);

        let vault = &mut ctx.accounts.vault;
        vault.trades = vault.trades.checked_add(1).ok_or(VaultError::MathOverflow)?;
        if spend_usdc.is_some() {
            vault.last_trade_ts = now;
        }
        if in_mint == config.usdc_mint {
            vault.total_usdc_spent = vault.total_usdc_spent.checked_add(spent).ok_or(VaultError::MathOverflow)?;
        } else {
            vault.total_usdc_bought = vault.total_usdc_bought.checked_add(received).ok_or(VaultError::MathOverflow)?;
        }
        emit!(Swapped { vault: vault_key, input_mint: in_mint, output_mint: out_mint, amount_in: spent, amount_out: received, mainnet_mint: out_mint, ts: now });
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

    /// Owner withdraws `amount` of any token the vault holds to their own
    /// account; with `close`, also closes the vault's account and reclaims its rent.
    pub fn withdraw_token(ctx: Context<WithdrawToken>, amount: u64, close: bool) -> Result<()> {
        let owner_key = ctx.accounts.owner.key();
        let agent_key = ctx.accounts.vault.agent;
        let bump = [ctx.accounts.vault.bump];
        let seeds: &[&[u8]] = &[VAULT_SEED, owner_key.as_ref(), agent_key.as_ref(), &bump];
        let tp = ctx.accounts.token_program.to_account_info();
        if amount > 0 {
            token_interface::transfer_checked(
                CpiContext::new_with_signer(tp.clone(), TransferChecked {
                    from: ctx.accounts.vault_token.to_account_info(),
                    mint: ctx.accounts.mint.to_account_info(),
                    to: ctx.accounts.owner_token.to_account_info(),
                    authority: ctx.accounts.vault.to_account_info(),
                }, &[seeds]),
                amount,
                ctx.accounts.mint.decimals,
            )?;
        }
        if close {
            ctx.accounts.vault_token.reload()?;
            require!(ctx.accounts.vault_token.amount == 0, VaultError::AccountNotEmpty);
            token_interface::close_account(CpiContext::new_with_signer(tp, token_interface::CloseAccount {
                account: ctx.accounts.vault_token.to_account_info(),
                destination: ctx.accounts.owner.to_account_info(),
                authority: ctx.accounts.vault.to_account_info(),
            }, &[seeds]))?;
        }
        emit!(TokenWithdrawn { vault: ctx.accounts.vault.key(), mint: ctx.accounts.mint.key(), amount, closed: close });
        Ok(())
    }

    /// Owner closes the vault: all USDC to the owner's token account, the vault's
    /// token account closed, and every lamport returned. Withdraw other tokens
    /// first with `withdraw_token`.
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

/// A trade that spends the vault's cash: the vault is active, the amount is
/// within the cap, and the interval since the last capped trade has passed.
fn check_capped_trade(vault: &Vault, usdc: u64, now: i64) -> Result<()> {
    require!(vault.active, VaultError::VaultInactive);
    require!(usdc <= vault.max_usdc_per_trade, VaultError::OverTradeCap);
    if vault.last_trade_ts != 0 {
        require!(now.saturating_sub(vault.last_trade_ts) >= vault.interval_secs as i64, VaultError::TooSoon);
    }
    Ok(())
}

/// Whether `acc` is an SPL or Token-2022 token account whose owner is the vault.
fn vault_token_account(acc: &AccountInfo, vault: &Pubkey) -> bool {
    if *acc.owner != token::ID && *acc.owner != TOKEN_2022_PROGRAM_ID {
        return false;
    }
    let Ok(data) = acc.try_borrow_data() else { return true };
    // Token-2022 accounts may carry extensions after the base 165 bytes.
    data.len() >= TOKEN_ACCOUNT_LEN && data[32..64] == vault.to_bytes()
}

#[account]
#[derive(InitSpace)]
pub struct Config {
    pub admin: Pubkey,
    pub usdc_mint: Pubkey,
    /// USDC base units (6 decimals) per 1 SOL.
    pub price_usdc_per_sol: u64,
    /// Test network: swaps are minted mock swaps, never Jupiter.
    pub mock: bool,
    /// Admin kill switch for every agent trade on this network.
    pub paused: bool,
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
    /// USDC received: SOL conversions and sells.
    pub total_usdc_bought: u64,
    pub trades: u64,
    /// USDC spent on buys.
    pub total_usdc_spent: u64,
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
pub struct InitLiveConfig<'info> {
    #[account(mut)]
    pub admin: Signer<'info>,
    #[account(init, payer = admin, space = 8 + Config::INIT_SPACE, seeds = [CONFIG_SEED], bump)]
    pub config: Account<'info, Config>,
    #[account(mint::decimals = USDC_DECIMALS)]
    pub usdc_mint: Account<'info, Mint>,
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
pub struct BuyTestUsdc<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,
    #[account(seeds = [VAULT_SEED, owner.key().as_ref(), vault.agent.as_ref()], bump = vault.bump, has_one = owner)]
    pub vault: Account<'info, Vault>,
    #[account(mut, seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Account<'info, Config>,
    #[account(mut, address = config.usdc_mint)]
    pub usdc_mint: Account<'info, Mint>,
    #[account(mut, associated_token::mint = usdc_mint, associated_token::authority = vault)]
    pub vault_usdc: Account<'info, TokenAccount>,
    pub token_program: Program<'info, Token>,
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
#[instruction(side: u8, mainnet_mint: Pubkey, decimals: u8)]
pub struct SwapMock<'info> {
    pub agent: Signer<'info>,
    /// The admin vouches for the price and pays for new mirror accounts.
    #[account(mut, address = config.admin)]
    pub admin: Signer<'info>,
    #[account(mut, seeds = [VAULT_SEED, vault.owner.as_ref(), agent.key().as_ref()], bump = vault.bump, has_one = agent)]
    pub vault: Account<'info, Vault>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Account<'info, Config>,
    #[account(mut, address = config.usdc_mint)]
    pub usdc_mint: Account<'info, Mint>,
    #[account(mut, associated_token::mint = usdc_mint, associated_token::authority = vault)]
    pub vault_usdc: Account<'info, TokenAccount>,
    #[account(
        init_if_needed, payer = admin, seeds = [MIRROR_SEED, mainnet_mint.as_ref()], bump,
        mint::decimals = decimals, mint::authority = config
    )]
    pub mirror_mint: Account<'info, Mint>,
    #[account(init_if_needed, payer = admin, associated_token::mint = mirror_mint, associated_token::authority = vault)]
    pub vault_mirror: Account<'info, TokenAccount>,
    pub token_program: Program<'info, Token>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct WrapSol<'info> {
    /// Pays for the wrapped-SOL account the first time.
    #[account(mut)]
    pub payer: Signer<'info>,
    pub agent: Signer<'info>,
    #[account(mut, seeds = [VAULT_SEED, vault.owner.as_ref(), agent.key().as_ref()], bump = vault.bump, has_one = agent)]
    pub vault: Account<'info, Vault>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Account<'info, Config>,
    #[account(address = NATIVE_MINT)]
    pub wsol_mint: Account<'info, Mint>,
    #[account(init_if_needed, payer = payer, associated_token::mint = wsol_mint, associated_token::authority = vault)]
    pub vault_wsol: Account<'info, TokenAccount>,
    pub token_program: Program<'info, Token>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct SwapJupiter<'info> {
    pub agent: Signer<'info>,
    #[account(mut, seeds = [VAULT_SEED, vault.owner.as_ref(), agent.key().as_ref()], bump = vault.bump, has_one = agent)]
    pub vault: Account<'info, Vault>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Account<'info, Config>,
    #[account(mut, token::authority = vault)]
    pub source: InterfaceAccount<'info, AnyTokenAccount>,
    #[account(mut, token::authority = vault)]
    pub destination: InterfaceAccount<'info, AnyTokenAccount>,
    /// CHECK: only Jupiter v6 may route the swap.
    #[account(address = JUPITER_PROGRAM_ID)]
    pub jupiter_program: UncheckedAccount<'info>,
}

#[derive(Accounts)]
pub struct WithdrawToken<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,
    #[account(seeds = [VAULT_SEED, owner.key().as_ref(), vault.agent.as_ref()], bump = vault.bump, has_one = owner)]
    pub vault: Account<'info, Vault>,
    #[account(mint::token_program = token_program)]
    pub mint: InterfaceAccount<'info, AnyMint>,
    #[account(mut, token::mint = mint, token::authority = vault, token::token_program = token_program)]
    pub vault_token: InterfaceAccount<'info, AnyTokenAccount>,
    #[account(
        init_if_needed, payer = owner,
        associated_token::mint = mint, associated_token::authority = owner, associated_token::token_program = token_program
    )]
    pub owner_token: InterfaceAccount<'info, AnyTokenAccount>,
    pub token_program: Interface<'info, TokenInterface>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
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
pub struct Swapped { pub vault: Pubkey, pub input_mint: Pubkey, pub output_mint: Pubkey, pub amount_in: u64, pub amount_out: u64, pub mainnet_mint: Pubkey, pub ts: i64 }
#[event]
pub struct TokenWithdrawn { pub vault: Pubkey, pub mint: Pubkey, pub amount: u64, pub closed: bool }
#[event]
pub struct PausedSet { pub paused: bool }
#[event]
pub struct TestUsdcBought { pub vault: Pubkey, pub lamports: u64, pub usdc_amount: u64 }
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
    #[msg("Vault does not hold enough funds")]
    InsufficientFunds,
    #[msg("Price must be greater than zero")]
    InvalidPrice,
    #[msg("Arithmetic overflow")]
    MathOverflow,
    #[msg("Only the test-network mock swap is available here")]
    SwapRouteNotImplemented,
    #[msg("Trading is paused on this network")]
    TradingPaused,
    #[msg("Side is 0 (buy) or 1 (sell)")]
    InvalidSide,
    #[msg("Mirror token decimals do not match")]
    MirrorDecimals,
    #[msg("Jupiter swaps run only on a live (non-mock) network")]
    LiveSwapOnly,
    #[msg("Source and destination are the same asset")]
    SameAsset,
    #[msg("A swap must have the vault's USDC on exactly one side")]
    NotAgainstUsdc,
    #[msg("The swap route may not touch other vault accounts")]
    RouteTouchesVault,
    #[msg("The swap spent more than allowed")]
    SwapOverspent,
    #[msg("The swap returned less than the minimum")]
    SwapUnderdelivered,
    #[msg("Token account still holds a balance")]
    AccountNotEmpty,
}
