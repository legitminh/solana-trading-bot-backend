//! An agent's trades tab: what it can do right now, and every trade it made.
//!
//! - Capability: the network and whether its money is real, the admin pause,
//!   the vault's switch, interval and per-trade cap, its cash and holdings.
//!   On test networks a holding is a mirror token; it is shown as the mainnet
//!   token it mirrors.
//! - Trades: copy agents' fills from the signed ledger (paper and every chain
//!   they were promoted to), timed-buy agents' purchases from their events.
//!   Each names its own transaction on a chain, and copies name the leader's.

use crate::agents::load_owned;
use crate::auth::AuthUser;
use crate::chain::{token_program, Chain};
use crate::error::{ApiError, ApiResult};
use crate::networks::Network;
use crate::wallets::{Paged, PageQuery};
use crate::AppState;
use axum::extract::{Path, Query, State};
use axum::Json;
use chrono::{DateTime, Utc};
use serde::Serialize;
use solana_client::rpc_request::TokenAccountsFilter;
use solana_sdk::pubkey::Pubkey;
use std::collections::HashMap;
use uuid::Uuid;

const TOKEN_2022: &str = "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb";

#[derive(Serialize)]
pub struct Holding {
    /// The mainnet token (a test network's mirror token is mapped back to it).
    mint: String,
    amount: f64,
    /// Set on test networks: the vault holds this mirror token.
    mirror: Option<String>,
}

#[derive(Serialize, Default)]
pub struct VaultView {
    address: String,
    owner: String,
    active: bool,
    interval_secs: u64,
    max_usdc_per_trade: u64,
    last_trade_ts: i64,
    usdc: u64,
    spendable_lamports: u64,
    /// The agent's own key, which pays its fees, and all gas it has taken from the vault.
    agent_lamports: u64,
    total_gas_lamports: u64,
}

#[derive(Serialize)]
pub struct Capability {
    network: String,
    real_money: bool,
    kind: String,
    status: String,
    /// The admin's kill switch for the network; `None` on paper.
    network_paused: Option<bool>,
    vault: Option<VaultView>,
    /// Cash the agent can spend: the paper book's cash, or the vault's USDC.
    cash_usd: f64,
    holdings: Vec<Holding>,
    /// Set when the vault could not be read.
    error: Option<String>,
}

#[derive(Serialize, sqlx::FromRow)]
pub struct TradeRow {
    ts: DateTime<Utc>,
    network: String,
    side: String,
    mint: Option<String>,
    tokens: Option<f64>,
    usd: Option<f64>,
    price: Option<f64>,
    leader: Option<String>,
    leader_signature: Option<String>,
    tx_signature: Option<String>,
    note: Option<String>,
}

#[derive(Serialize)]
pub struct TradesView {
    capability: Capability,
    trades: Paged<TradeRow>,
}

/// The vault's token accounts with a balance, under both token programs.
async fn token_accounts(chain: &Chain, owner: &Pubkey) -> anyhow::Result<Vec<(String, f64)>> {
    let mut out = Vec::new();
    for program in [token_program(), TOKEN_2022.parse().unwrap()] {
        for keyed in chain.rpc.get_token_accounts_by_owner(owner, TokenAccountsFilter::ProgramId(program)).await? {
            let v = serde_json::to_value(&keyed.account)?;
            let info = &v["data"]["parsed"]["info"];
            let (Some(mint), Some(amount)) = (info["mint"].as_str(), info["tokenAmount"]["uiAmount"].as_f64()) else { continue };
            if amount > 0.0 {
                out.push((mint.to_string(), amount));
            }
        }
    }
    Ok(out)
}

pub async fn trades(State(state): State<AppState>, AuthUser(user): AuthUser, Path(id): Path<Uuid>, Query(q): Query<PageQuery>) -> ApiResult<Json<TradesView>> {
    let agent = load_owned(&state, user, id).await?;
    let network = Network::parse(&agent.network).ok_or_else(|| ApiError::BadRequest("unknown network".into()))?;
    let per_page = q.per_page.unwrap_or(20).clamp(5, 200);
    let page = q.page.unwrap_or(1).max(1);
    let mut capability = Capability {
        network: agent.network.clone(), real_money: network.real_money(), kind: agent.kind.clone(), status: agent.status.clone(),
        network_paused: None, vault: None, cash_usd: 0.0, holdings: vec![], error: None,
    };

    // Every mint the agent ever traded, so mirror tokens can be named by their mainnet token.
    let traded: Vec<String> = sqlx::query_scalar("SELECT DISTINCT mint FROM paper_ledger WHERE agent_id = $1 AND mint IS NOT NULL").bind(id).fetch_all(&state.db).await?;

    if network == Network::Paper {
        let lanes: Vec<(f64,)> = sqlx::query_as("SELECT cash_usd FROM paper_lanes WHERE agent_id = $1").bind(id).fetch_all(&state.db).await?;
        let reserve: f64 = sqlx::query_scalar("SELECT paper_reserve_usd FROM agents WHERE id = $1").bind(id).fetch_one(&state.db).await?;
        capability.cash_usd = lanes.iter().map(|l| l.0).sum::<f64>() + reserve;
        let positions: Vec<(String, f64)> = sqlx::query_as("SELECT mint, sum(amount) FROM paper_positions WHERE agent_id = $1 GROUP BY mint").bind(id).fetch_all(&state.db).await?;
        capability.holdings = positions.into_iter().filter(|p| p.1 > 0.0).map(|(mint, amount)| Holding { mint, amount, mirror: None }).collect();
    } else if let (Ok(net), Some(addr)) = (state.nets.for_agent(&agent.network), agent.vault_address.as_deref().and_then(|a| a.parse::<Pubkey>().ok())) {
        let read = async {
            let program = net.chain.program_config().await?;
            let vault = net.chain.vault(&addr).await?;
            let accounts = token_accounts(&net.chain, &addr).await?;
            anyhow::Ok((program, vault, accounts))
        };
        match read.await {
            Ok((program, vault, accounts)) => {
                capability.network_paused = program.as_ref().map(|p| p.paused);
                let usdc_mint = program.as_ref().map(|p| p.usdc_mint.to_string());
                let mirrors: HashMap<String, String> = traded.iter()
                    .filter_map(|m| m.parse::<Pubkey>().ok().map(|k| (net.chain.mirror_mint(&k).to_string(), m.clone())))
                    .collect();
                capability.holdings = accounts.into_iter()
                    .filter(|(mint, _)| Some(mint) != usdc_mint.as_ref())
                    .map(|(mint, amount)| match mirrors.get(&mint) {
                        Some(real) => Holding { mint: real.clone(), amount, mirror: Some(mint) },
                        None => Holding { mint, amount, mirror: None },
                    })
                    .collect();
                let agent_lamports = match agent.pubkey.parse::<Pubkey>() {
                    Ok(k) => net.chain.rpc.get_balance(&k).await.unwrap_or(0),
                    Err(_) => 0,
                };
                if let Some(v) = vault {
                    capability.cash_usd = v.usdc_balance as f64 / 1e6;
                    capability.vault = Some(VaultView {
                        address: v.address, owner: v.owner, active: v.active, interval_secs: v.interval_secs, max_usdc_per_trade: v.max_usdc_per_trade,
                        last_trade_ts: v.last_trade_ts, usdc: v.usdc_balance, spendable_lamports: v.spendable_lamports,
                        agent_lamports, total_gas_lamports: v.total_gas_lamports,
                    });
                }
            }
            Err(e) => capability.error = Some(format!("{e:#}")),
        }
    }

    let trades = if agent.kind == "copy" {
        let total: i64 = sqlx::query_scalar("SELECT count(*) FROM paper_ledger WHERE agent_id = $1 AND kind IN ('buy', 'sell')").bind(id).fetch_one(&state.db).await?;
        let items: Vec<TradeRow> = sqlx::query_as(
            "SELECT ts, network, kind AS side, mint, token_amount AS tokens, usd, price_usd AS price, leader, leader_signature, tx_signature, note
             FROM paper_ledger WHERE agent_id = $1 AND kind IN ('buy', 'sell') ORDER BY seq DESC LIMIT $2 OFFSET $3",
        ).bind(id).bind(per_page).bind((page - 1) * per_page).fetch_all(&state.db).await?;
        Paged { items, total, page, per_page, excluded_young: None }
    } else {
        // Timed buys: each trade bought USDC with SOL; the USDC amount is both the tokens and the dollars.
        let total: i64 = sqlx::query_scalar("SELECT count(*) FROM agent_events WHERE agent_id = $1 AND kind = 'trade'").bind(id).fetch_one(&state.db).await?;
        let items: Vec<TradeRow> = sqlx::query_as(
            "SELECT created_at AS ts, $4::text AS network, 'buy' AS side, NULL::text AS mint, usdc / 1e6 AS tokens, usdc / 1e6 AS usd,
                    CASE WHEN lamports > 0 THEN (usdc / 1e6) / (lamports / 1e9) END AS price,
                    NULL::text AS leader, NULL::text AS leader_signature, tx_signature, message AS note
             FROM agent_events WHERE agent_id = $1 AND kind = 'trade' ORDER BY id DESC LIMIT $2 OFFSET $3",
        ).bind(id).bind(per_page).bind((page - 1) * per_page).bind(&agent.network).fetch_all(&state.db).await?;
        Paged { items, total, page, per_page, excluded_young: None }
    };
    Ok(Json(TradesView { capability, trades }))
}
