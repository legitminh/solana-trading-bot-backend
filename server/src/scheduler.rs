//! Wakes running agents when their interval is due. For now every agent runs
//! the same placeholder strategy: buy up to its per-trade cap (1 USDC) each
//! interval. Strategy logic will plug in at `decide`.

use crate::chain::ProgramConfig;
use crate::networks::Net;
use crate::crypto::{event_message, open_agent_key};
use crate::AppState;
use anyhow::Result;
use chrono::{DateTime, Utc};
use solana_sdk::pubkey::Pubkey;
use solana_sdk::signature::{Keypair, Signer};
use std::str::FromStr;
use std::time::Duration;
use uuid::Uuid;

/// Smallest buy worth a transaction: 0.001 USDC.
const MIN_TRADE_USDC: u64 = 1_000;
/// How long a claimed agent is leased before another worker may retry it.
const LEASE_SECS: i64 = 60;

#[derive(sqlx::FromRow)]
struct DueAgent {
    id: Uuid,
    secret_enc: Vec<u8>,
    secret_nonce: Vec<u8>,
    vault_address: Option<String>,
    max_usdc_per_trade: i64,
    network: String,
}

pub fn spawn(state: AppState) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(state.cfg.scheduler_tick_ms));
        loop {
            tick.tick().await;
            if let Err(e) = run_due(&state).await {
                tracing::warn!("scheduler: {e:#}");
            }
        }
    });
}

async fn run_due(state: &AppState) -> Result<()> {
    // Claim due agents with a lease so concurrent server replicas never double-run one.
    let due: Vec<DueAgent> = sqlx::query_as(
        "UPDATE agents SET next_run_at = now() + make_interval(secs => $1)
         WHERE id IN (
            SELECT id FROM agents WHERE kind = 'dca' AND status = 'running' AND next_run_at <= now()
            ORDER BY next_run_at LIMIT 20 FOR UPDATE SKIP LOCKED)
         RETURNING id, secret_enc, secret_nonce, vault_address, max_usdc_per_trade, network",
    )
    .bind(LEASE_SECS as f64)
    .fetch_all(&state.db)
    .await?;
    for agent in due {
        let state = state.clone();
        tokio::spawn(async move {
            let id = agent.id;
            if let Err(e) = wake(&state, agent).await {
                tracing::warn!(agent = %id, "wake failed: {e:#}");
            }
        });
    }
    Ok(())
}

enum Decision {
    Buy(u64),
    Stop(String),
    Wait(i64),
}

/// The agent's strategy hook. Today: buy min(cap, what the vault can afford).
fn decide(spendable_lamports: u64, cap: u64, cfg: &ProgramConfig) -> Decision {
    let affordable = (spendable_lamports as u128 * cfg.price_usdc_per_sol as u128 / 1_000_000_000) as u64;
    let amount = cap.min(affordable);
    if amount < MIN_TRADE_USDC {
        return Decision::Stop("vault is out of SOL; deposit more to keep trading".into());
    }
    Decision::Buy(amount)
}

async fn wake(state: &AppState, agent: DueAgent) -> Result<()> {
    let keypair = open_agent_key(&state.cfg.agent_master_key, &agent.secret_enc, &agent.secret_nonce)?;
    let Ok(net) = state.nets.for_agent(&agent.network) else {
        return stop(state, &agent.id, &keypair, &format!("{} is not enabled on this server", agent.network)).await;
    };
    let Some(vault_addr) = agent.vault_address.as_deref().and_then(|a| Pubkey::from_str(a).ok()) else {
        return stop(state, &agent.id, &keypair, "no vault linked").await;
    };
    let Some(vault) = net.chain.vault(&vault_addr).await? else {
        return stop(state, &agent.id, &keypair, "vault was closed").await;
    };
    if !vault.active {
        return stop(state, &agent.id, &keypair, "paused from the wallet").await;
    }
    let Some(mut cfg) = net.chain.program_config().await? else {
        anyhow::bail!("program config is missing");
    };
    // Mainnet prices SOL with Pyth (the program caps conversions with the same account).
    if !cfg.mock {
        cfg.price_usdc_per_sol = net.chain.pyth_sol_price().await?;
    }
    let now = Utc::now().timestamp();
    let cap = vault.max_usdc_per_trade.min(agent.max_usdc_per_trade as u64);
    let decision = if vault.last_trade_ts != 0 && vault.last_trade_ts + (vault.interval_secs as i64) > now {
        Decision::Wait(vault.last_trade_ts + vault.interval_secs as i64)
    } else {
        decide(vault.spendable_lamports, cap, &cfg)
    };

    match decision {
        Decision::Stop(reason) => stop(state, &agent.id, &keypair, &reason).await,
        Decision::Wait(at) => reschedule(state, &agent.id, at).await,
        Decision::Buy(usdc) => {
            // The agent pays its own fees from the vault's SOL.
            if let Err(e) = net.chain.ensure_gas(&keypair, &vault).await {
                return stop(state, &agent.id, &keypair, &format!("{e:#}")).await;
            }
            let lamports = ((usdc as u128 * 1_000_000_000 + cfg.price_usdc_per_sol as u128 - 1) / cfg.price_usdc_per_sol as u128) as i64;
            // Test networks mint mock USDC at the config price; mainnet converts through Jupiter.
            let result = if cfg.mock {
                net.chain.trade(&keypair, &vault_addr, &cfg.usdc_mint, usdc).await.map(|sig| (sig.to_string(), lamports, usdc))
            } else {
                crate::live::convert_sol(state, net, &keypair, &vault_addr, &cfg.usdc_mint, cfg.price_usdc_per_sol, usdc).await
                    .map(|(sig, spent, got)| (sig, spent as i64, got))
            };
            match result {
                Ok((sig, lamports, usdc)) => {
                    let msg = format!("bought {} USDC for {} SOL", fmt_units(usdc, 6), fmt_units(lamports as u64, 9));
                    record(state, &agent.id, &keypair, "trade", &msg, Some(&sig), Some(lamports), Some(usdc as i64)).await?;
                    reschedule(state, &agent.id, Utc::now().timestamp() + vault.interval_secs as i64).await
                }
                Err(e) => {
                    let text = format!("{e:#}");
                    if text.contains("interval has not elapsed") {
                        // The cluster clock lags wall time; try again shortly.
                        return reschedule(state, &agent.id, Utc::now().timestamp() + 3).await;
                    }
                    record(state, &agent.id, &keypair, "error", &format!("trade failed: {text}"), None, None, None).await?;
                    reschedule(state, &agent.id, Utc::now().timestamp() + vault.interval_secs as i64).await
                }
            }
        }
    }
}

async fn reschedule(state: &AppState, id: &Uuid, at: i64) -> Result<()> {
    let at = DateTime::<Utc>::from_timestamp(at, 0).unwrap_or_else(Utc::now);
    sqlx::query("UPDATE agents SET next_run_at = $2 WHERE id = $1 AND status = 'running'").bind(id).bind(at).execute(&state.db).await?;
    Ok(())
}

async fn stop(state: &AppState, id: &Uuid, keypair: &Keypair, reason: &str) -> Result<()> {
    sqlx::query("UPDATE agents SET status = 'idle', next_run_at = NULL WHERE id = $1").bind(id).execute(&state.db).await?;
    record(state, id, keypair, "stopped", reason, None, None, None).await
}

/// Stores an event signed by the agent's own key, so its history is attributable.
#[allow(clippy::too_many_arguments)]
async fn record(state: &AppState, id: &Uuid, keypair: &Keypair, kind: &str, message: &str, tx: Option<&str>, lamports: Option<i64>, usdc: Option<i64>) -> Result<()> {
    let ts = Utc::now().timestamp();
    let signature = keypair.sign_message(event_message(id, kind, message, tx, ts).as_bytes());
    sqlx::query(
        "INSERT INTO agent_events (agent_id, kind, message, tx_signature, lamports, usdc, agent_signature, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, to_timestamp($8))",
    )
    .bind(id)
    .bind(kind)
    .bind(message)
    .bind(tx)
    .bind(lamports)
    .bind(usdc)
    .bind(signature.to_string())
    .bind(ts as f64)
    .execute(&state.db)
    .await?;
    tracing::info!(agent = %id, pubkey = %keypair.pubkey(), kind, "{message}");
    Ok(())
}

fn fmt_units(amount: u64, decimals: u32) -> String {
    let s = format!("{:.*}", decimals as usize, amount as f64 / 10f64.powi(decimals as i32));
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// Keeps a test network's SOL price near the real SOL/USD price for mock swaps.
/// (Mainnet reads Pyth's SOL/USD account instead.)
pub fn spawn_price_feed(net: std::sync::Arc<Net>) {
    tokio::spawn(async move {
        let http = reqwest::Client::new();
        let mut tick = tokio::time::interval(Duration::from_secs(600));
        loop {
            tick.tick().await;
            match fetch_sol_price(&http).await {
                Ok(price) => match net.chain.set_price(&net.platform, price).await {
                    Ok(_) => tracing::info!(network = net.network.as_str(), "mock swap price set to {} USDC/SOL", fmt_units(price, 6)),
                    Err(e) => tracing::warn!(network = net.network.as_str(), "set_price: {e:#}"),
                },
                Err(e) => tracing::warn!("price feed: {e:#}"),
            }
        }
    });
}

pub async fn fetch_sol_price(http: &reqwest::Client) -> Result<u64> {
    let v: serde_json::Value = http
        .get("https://api.coingecko.com/api/v3/simple/price?ids=solana&vs_currencies=usd")
        .header("user-agent", "tallyhand-agent-server/0.1")
        .header("accept", "application/json")
        .timeout(Duration::from_secs(8))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let usd = v["solana"]["usd"].as_f64().ok_or_else(|| anyhow::anyhow!("price missing in response"))?;
    Ok((usd * 1_000_000.0).round() as u64)
}
