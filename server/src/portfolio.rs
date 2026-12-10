//! A user's portfolio: what every agent holds now, and one history of every
//! trade across agents. Three kinds of money are never added together:
//! real funds in mainnet vaults, test funds in devnet/localnet vaults, and
//! simulated money in paper-trading agents.

use crate::auth::AuthUser;
use crate::error::ApiResult;
use crate::market;
use crate::wallets::{PageQuery, Paged};
use crate::AppState;
use axum::extract::{Query, State};
use axum::Json;
use chrono::{DateTime, Utc};
use serde::Serialize;
use solana_sdk::pubkey::Pubkey;
use std::str::FromStr;
use uuid::Uuid;

#[derive(Serialize, Default)]
pub struct Bucket {
    /// Value now, USD.
    value_usd: f64,
    /// What went in (deposits, or the paper starting balance), USD. None when unknown.
    invested_usd: Option<f64>,
    agents: usize,
}

#[derive(Serialize)]
pub struct Holding {
    agent_id: Uuid,
    name: String,
    kind: String,
    /// "real", "test" or "paper".
    money: &'static str,
    status: String,
    value_usd: f64,
    invested_usd: Option<f64>,
    detail: String,
}

#[derive(Serialize)]
pub struct Portfolio {
    real: Bucket,
    test: Bucket,
    paper: Bucket,
    holdings: Vec<Holding>,
    sol_price_usd: Option<f64>,
    cluster: String,
}

pub async fn summary(State(state): State<AppState>, AuthUser(user): AuthUser) -> ApiResult<Json<Portfolio>> {
    let agents: Vec<(Uuid, String, String, String, Option<String>, Option<DateTime<Utc>>, String)> = sqlx::query_as(
        "SELECT id, name, kind, status, vault_address, paper_started_at, network FROM agents WHERE user_id = $1 ORDER BY created_at",
    ).bind(user).fetch_all(&state.db).await?;
    let sol = market::current_prices(&state.http, &[market::WSOL.to_string()]).await.get(market::WSOL).copied();
    let cluster = state.nets.default.map_or("paper", |n| n.cluster()).to_string();
    let mut out = Portfolio { real: Bucket::default(), test: Bucket::default(), paper: Bucket::default(), holdings: vec![], sol_price_usd: sol, cluster };
    for (id, name, kind, status, vault, started, network) in agents {
        if kind == "copy" {
            let Some(_) = started else { continue };
            let Ok(Some((equity, starting))) = crate::paper::value(&state, id).await else { continue };
            // A promoted copy agent's book tracks its vault: test or real money, not paper.
            let (money, bucket, detail) = match network.as_str() {
                "paper" => ("paper", &mut out.paper, "simulated money, copying wallets".to_string()),
                "mainnet" => ("real", &mut out.real, "copying wallets from a mainnet vault".to_string()),
                n => ("test", &mut out.test, format!("copying wallets from a {n} vault")),
            };
            add(bucket, equity, Some(starting));
            out.holdings.push(Holding { agent_id: id, name, kind, money, status, value_usd: equity, invested_usd: Some(starting), detail });
            continue;
        }
        let Some(addr) = vault.as_deref().and_then(|a| Pubkey::from_str(a).ok()) else { continue };
        let Ok(net) = state.nets.for_agent(&network) else { continue };
        let Ok(Some(v)) = net.chain.vault(&addr).await else { continue };
        let vault_money: &'static str = if net.network.real_money() { "real" } else { "test" };
        let usdc = v.usdc_balance as f64 / 1e6;
        let sol_held = v.lamports as f64 / 1e9;
        let value = usdc + sol.map_or(0.0, |p| p * sol_held);
        // Deposits are not tracked on-chain; spent + held is what went in, at today's SOL price.
        let invested = sol.map(|p| p * (sol_held + v.total_lamports_spent as f64 / 1e9));
        let bucket = if vault_money == "real" { &mut out.real } else { &mut out.test };
        add(bucket, value, invested);
        out.holdings.push(Holding {
            agent_id: id, name, kind, money: vault_money, status, value_usd: value, invested_usd: invested,
            detail: format!("{sol_held:.4} SOL + {usdc:.2} USDC in the vault"),
        });
    }
    Ok(Json(out))
}

fn add(b: &mut Bucket, value: f64, invested: Option<f64>) {
    b.value_usd += value;
    // One agent with an unknown amount makes the bucket's total unknown.
    b.invested_usd = match (b.agents, b.invested_usd, invested) {
        (0, _, i) => i,
        (_, Some(a), Some(i)) => Some(a + i),
        _ => None,
    };
    b.agents += 1;
}

#[derive(Serialize, sqlx::FromRow)]
pub struct HistoryRow {
    ts: DateTime<Utc>,
    agent_id: Uuid,
    agent: String,
    /// "paper" or "vault".
    source: String,
    side: String,
    mint: Option<String>,
    usd: Option<f64>,
    note: Option<String>,
    /// Vault trades: our own transaction. Paper trades: the leader's transaction we copied.
    tx: Option<String>,
}

/// Every buy and sell across the user's agents, newest first.
pub async fn history(State(state): State<AppState>, AuthUser(user): AuthUser, Query(q): Query<PageQuery>) -> ApiResult<Json<Paged<HistoryRow>>> {
    let per_page = q.per_page.unwrap_or(20).clamp(5, 100);
    let page = q.page.unwrap_or(1).max(1);
    let union = "SELECT l.ts, a.id AS agent_id, a.name AS agent, 'paper' AS source, l.kind AS side, l.mint, l.usd, l.note, l.leader_signature AS tx
                 FROM paper_ledger l JOIN agents a ON a.id = l.agent_id WHERE a.user_id = $1 AND l.kind IN ('buy', 'sell')
                 UNION ALL
                 SELECT e.created_at, a.id, a.name, 'vault', 'buy', NULL, e.usdc / 1e6, e.message, e.tx_signature
                 FROM agent_events e JOIN agents a ON a.id = e.agent_id WHERE a.user_id = $1 AND e.kind = 'trade'";
    let total: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM ({union}) h")).bind(user).fetch_one(&state.db).await?;
    let items: Vec<HistoryRow> = sqlx::query_as(&format!("SELECT * FROM ({union}) h ORDER BY ts DESC LIMIT $2 OFFSET $3"))
        .bind(user).bind(per_page).bind((page - 1) * per_page).fetch_all(&state.db).await?;
    Ok(Json(Paged { items, total, page, per_page, excluded_young: None }))
}
