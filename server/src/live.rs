//! Real fills for agents on a chain network. Copy agents decide exactly as on
//! paper; this module turns a decision into a swap in the agent's vault and
//! reports what actually moved, so the book records real amounts.
//!
//! - Test networks: `swap_mock` at the live mainnet (Jupiter) price, with the
//!   rules' slippage and fees, so devnet results read like paper results.
//! - Mainnet: a Jupiter route wrapped in `swap_jupiter`; the program checks the
//!   outcome, and the amounts come from the vault's balances before and after.
//!
//! The vault's own limits (active, interval, per-trade cap, cash on hand) are
//! checked first, so a trade the program would refuse is recorded as a skip with
//! its reason instead of a failed transaction.

use crate::chain::{self, Chain};
use crate::copytrade::CopyConfig;
use crate::market::{self, Side};
use crate::networks::Net;
use crate::{jupiter, AppState};
use anyhow::{anyhow, Result};
use solana_sdk::compute_budget::ComputeBudgetInstruction;
use solana_sdk::pubkey::Pubkey;
use solana_sdk::signature::Keypair;
use solana_sdk::signer::Signer;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use uuid::Uuid;

/// Below one cent a swap is not worth its fee.
const MIN_USDC_UNITS: u64 = 10_000;
const COMPUTE_UNITS: u32 = 1_200_000;

#[derive(Debug, Clone)]
pub struct LiveFill {
    pub side: Side,
    pub tokens: f64,
    /// Spent on a buy, received on a sell.
    pub usd: f64,
    pub fee_usd: f64,
    pub tx: String,
    pub source: &'static str,
}

#[derive(Debug)]
pub enum Outcome {
    Filled(LiveFill),
    Skipped(String),
}

/// What to trade: buys are sized in USD, sells in tokens.
pub struct Order<'a> {
    pub mint: &'a str,
    pub side: Side,
    pub usd: f64,
    pub tokens: f64,
    /// Live USD price of the token, for mock fills.
    pub price: f64,
}

/// One live fill at a time per agent: the book is read, the swap sent, then the
/// result written, and a second signal must not read the book in between.
pub fn agent_lock(id: Uuid) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<Uuid, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    LOCKS.get_or_init(Default::default).lock().unwrap().entry(id).or_default().clone()
}

fn units(amount: f64, decimals: u8) -> u64 {
    (amount * 10f64.powi(decimals as i32)).floor().max(0.0) as u64
}
fn ui(units: u64, decimals: u8) -> f64 {
    units as f64 / 10f64.powi(decimals as i32)
}

pub async fn execute(state: &AppState, net: &Net, agent: &Keypair, vault_addr: &Pubkey, cfg: &CopyConfig, order: Order<'_>) -> Result<Outcome> {
    let skip = |why: &str| Ok(Outcome::Skipped(why.to_string()));
    let Some(program) = net.chain.program_config().await? else { return skip("the vault program is not set up on this network") };
    if program.paused {
        return skip("trading is paused on this network");
    }
    let Some(vault) = net.chain.vault(vault_addr).await? else { return skip("the vault was closed") };
    if !vault.active {
        return skip("the vault is paused from the wallet");
    }
    // The agent pays its own fees: top its key up from the vault's SOL when low.
    if let Err(e) = net.chain.ensure_gas(agent, &vault).await {
        return Ok(Outcome::Skipped(format!("{e:#}")));
    }
    let mint: Pubkey = order.mint.parse().map_err(|_| anyhow!("bad mint {}", order.mint))?;
    let info = market::mint_info(&state.http, state.history.rpc_url(), order.mint).await?;
    let fee_rate = cfg.fee_bps as f64 / 10_000.0;

    // Buys spend the vault's cash: interval, per-trade cap and balance all apply.
    let buy_units = if order.side == Side::Buy {
        let now = chrono::Utc::now().timestamp();
        if vault.last_trade_ts != 0 && now < vault.last_trade_ts + vault.interval_secs as i64 {
            return skip("the vault's trade interval has not passed");
        }
        let n = units(order.usd, 6).min(vault.max_usdc_per_trade).min(vault.usdc_balance);
        if n < MIN_USDC_UNITS {
            return skip(if vault.usdc_balance < MIN_USDC_UNITS { "the vault has no USDC left" } else { "below one cent after the vault's cap" });
        }
        n
    } else {
        0
    };

    if program.mock {
        let price = order.price;
        if !(price.is_finite() && price > 0.0) {
            return skip("no price available");
        }
        if order.side == Side::Buy {
            let usd = ui(buy_units, 6);
            let fee = usd * fee_rate;
            let out = units((usd - fee) / (price * (1.0 + cfg.slippage_bps_buy as f64 / 10_000.0)), info.decimals);
            if out == 0 {
                return skip("too small to buy a single unit");
            }
            let sig = net.chain.swap_mock(&net.platform, agent, vault_addr, &program.usdc_mint, true, &mint, info.decimals, buy_units, out).await?;
            return Ok(Outcome::Filled(LiveFill { side: Side::Buy, tokens: ui(out, info.decimals), usd, fee_usd: fee, tx: sig.to_string(), source: "mock swap at the Jupiter price" }));
        }
        let held = net.chain.token_balance(&Chain::ata(vault_addr, &net.chain.mirror_mint(&mint))).await?;
        let sell = units(order.tokens, info.decimals).min(held);
        if sell == 0 {
            return skip("the vault holds none of this token");
        }
        let gross = ui(sell, info.decimals) * price * (1.0 - cfg.slippage_bps_sell as f64 / 10_000.0);
        let fee = gross * fee_rate;
        let out = units(gross - fee, 6);
        if out == 0 {
            return skip("worth less than one USDC unit");
        }
        let sig = net.chain.swap_mock(&net.platform, agent, vault_addr, &program.usdc_mint, false, &mint, info.decimals, sell, out).await?;
        return Ok(Outcome::Filled(LiveFill { side: Side::Sell, tokens: ui(sell, info.decimals), usd: ui(out, 6), fee_usd: fee, tx: sig.to_string(), source: "mock swap at the Jupiter price" }));
    }

    // Mainnet: a Jupiter route between the vault's USDC and its token account.
    let usdc_ata = Chain::ata(vault_addr, &program.usdc_mint);
    let token_ata = Chain::ata_for(vault_addr, &mint, &info.token_program);
    // Buys may land in a token account the vault does not have yet; sells pay into its USDC account.
    let (source, destination, input, output, amount_in, slippage, create) = if order.side == Side::Buy {
        (usdc_ata, token_ata, program.usdc_mint, mint, buy_units, cfg.slippage_bps_buy, Some(info.token_program))
    } else {
        let held = net.chain.token_balance(&token_ata).await?;
        let sell = units(order.tokens, info.decimals).min(held);
        if sell == 0 {
            return skip("the vault holds none of this token");
        }
        (token_ata, usdc_ata, mint, program.usdc_mint, sell, cfg.slippage_bps_sell, None)
    };
    let (tx, spent, got) = jupiter_swap(state, net, agent, vault_addr, source, destination, input, output, amount_in, slippage, create).await?;
    let fill = if order.side == Side::Buy {
        LiveFill { side: Side::Buy, tokens: ui(got, info.decimals), usd: ui(spent, 6), fee_usd: 0.0, tx, source: "jupiter" }
    } else {
        LiveFill { side: Side::Sell, tokens: ui(spent, info.decimals), usd: ui(got, 6), fee_usd: 0.0, tx, source: "jupiter" }
    };
    Ok(Outcome::Filled(fill))
}

/// Routes `amount_in` of `input` through Jupiter inside the vault and returns
/// the transaction with what actually left `source` and reached `destination`.
/// `new_destination_program` creates the destination account first (buys of a new token).
#[allow(clippy::too_many_arguments)]
async fn jupiter_swap(state: &AppState, net: &Net, agent: &Keypair, vault: &Pubkey, source: Pubkey, destination: Pubkey,
    input: Pubkey, output: Pubkey, amount_in: u64, slippage_bps: u32, new_destination_program: Option<Pubkey>) -> Result<(String, u64, u64)> {
    let route = jupiter::route(&state.http, &input, &output, amount_in, slippage_bps, vault).await?;
    if route.in_amount != amount_in {
        return Err(anyhow!("Jupiter quoted {} instead of {amount_in}", route.in_amount));
    }
    let mut ixs = vec![ComputeBudgetInstruction::set_compute_unit_limit(COMPUTE_UNITS)];
    if let Some(program) = new_destination_program {
        // The agent pays the new token account's rent from its gas.
        ixs.push(Chain::create_ata_idempotent(&agent.pubkey(), vault, &output, &program));
    }
    let before = (net.chain.token_balance(&source).await?, net.chain.token_balance(&destination).await?);
    ixs.push(net.chain.swap_jupiter_ix(&agent.pubkey(), vault, &source, &destination, amount_in, route.min_out, &route.accounts, &route.data));
    let sig = net.chain.send_v0(&ixs, agent, &[], &route.lookup_tables).await?;
    let after = (net.chain.token_balance(&source).await?, net.chain.token_balance(&destination).await?);
    let got = after.1.saturating_sub(before.1);
    tracing::info!(%sig, quoted = route.out_amount, min = route.min_out, got, "jupiter swap");
    Ok((sig.to_string(), before.0.saturating_sub(after.0), got))
}

/// Mainnet timed buys: converts vault SOL worth `usdc_units` into USDC through
/// Jupiter (the program caps it at Pyth's SOL price). The agent pays the fees. Returns the
/// transaction, lamports spent and USDC received.
pub async fn convert_sol(state: &AppState, net: &Net, agent: &Keypair, vault: &Pubkey, usdc_mint: &Pubkey, price_usdc_per_sol: u64, usdc_units: u64) -> Result<(String, u64, u64)> {
    let lamports = (usdc_units as u128 * 1_000_000_000 / price_usdc_per_sol.max(1) as u128) as u64;
    let wsol = Chain::ata(vault, &chain::native_mint());
    let usdc = Chain::ata(vault, usdc_mint);
    let route = jupiter::route(&state.http, &chain::native_mint(), usdc_mint, lamports, 100, vault).await?;
    let ixs = vec![
        ComputeBudgetInstruction::set_compute_unit_limit(COMPUTE_UNITS),
        net.chain.wrap_sol_ix(&agent.pubkey(), &agent.pubkey(), vault, lamports),
        net.chain.swap_jupiter_ix(&agent.pubkey(), vault, &wsol, &usdc, lamports, route.min_out, &route.accounts, &route.data),
    ];
    let before = net.chain.token_balance(&usdc).await?;
    let sig = net.chain.send_v0(&ixs, agent, &[], &route.lookup_tables).await?;
    let got = net.chain.token_balance(&usdc).await?.saturating_sub(before);
    Ok((sig.to_string(), lamports, got))
}
