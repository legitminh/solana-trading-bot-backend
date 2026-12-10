//! Market discovery: samples the newest swaps through DEX programs (Jupiter by
//! default), records every trade it sees, and starts tracking wallets that
//! trade big, so strong traders are found without anyone adding them.
//!
//! Sampling is budgeted: each run is one Helius Enhanced Transactions call
//! (~100 credits, up to 100 swaps). A promoted wallet's history sync is the
//! expensive part, so promotions are capped per day.

use crate::market::{self, Trade};
use crate::wallets;
use crate::AppState;
use anyhow::Result;
use std::collections::HashMap;
use std::time::Duration;

pub struct Settings {
    pub every_secs: u64,
    pub programs: Vec<String>,
    pub promote_min_usd: f64,
    pub promote_per_day: i64,
    pub rpc_sample: usize,
}

impl Settings {
    pub fn from_env() -> Self {
        let num = |k: &str, d: f64| std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d);
        Self {
            every_secs: num("DISCOVERY_SECS", 600.0) as u64,
            programs: std::env::var("DISCOVERY_PROGRAMS").ok().filter(|v| !v.trim().is_empty())
                .map(|v| v.split(',').map(|p| p.trim().to_string()).filter(|p| !p.is_empty()).collect())
                .unwrap_or_else(|| vec![market::JUPITER_V6.to_string()]),
            promote_min_usd: num("PROMOTE_MIN_USD", 1_000.0),
            promote_per_day: num("PROMOTE_PER_DAY", 3.0) as i64,
            rpc_sample: num("DISCOVERY_RPC_SAMPLE", 20.0) as usize,
        }
    }
}

pub fn spawn(state: AppState) {
    let every = state.discovery.every_secs;
    if every == 0 {
        tracing::info!("discovery off (DISCOVERY_SECS=0)");
        return;
    }
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(every));
        loop {
            tick.tick().await;
            for program in state.discovery.programs.clone() {
                run_once(&state, &program).await;
            }
        }
    });
}

#[derive(serde::Serialize, Default)]
pub struct RunResult {
    pub program: String,
    pub fetched: usize,
    pub trades: usize,
    pub new_trades: usize,
    pub promoted: usize,
    pub error: Option<String>,
}

/// One sample of a program's newest swaps. Never fails: errors are recorded on the run.
pub async fn run_once(state: &AppState, program: &str) -> RunResult {
    let mut r = RunResult { program: program.to_string(), ..Default::default() };
    if let Err(e) = sample(state, program, &mut r).await {
        tracing::warn!(program, "discovery: {e:#}");
        r.error = Some(format!("{e:#}"));
    }
    let _ = sqlx::query("INSERT INTO discovery_runs (program, fetched, trades, new_trades, promoted, error) VALUES ($1, $2, $3, $4, $5, $6)")
        .bind(&r.program).bind(r.fetched as i32).bind(r.trades as i32).bind(r.new_trades as i32).bind(r.promoted as i32).bind(&r.error)
        .execute(&state.db).await;
    r
}

async fn sample(state: &AppState, program: &str, r: &mut RunResult) -> Result<()> {
    let (fetched, swaps) = state.history.program_swaps(&state.http, program, state.discovery.rpc_sample).await?;
    r.fetched = fetched;
    let sol = wallets::sol_prices(state).await;
    let live_sol = market::current_prices(&state.http, &[market::WSOL.to_string()]).await.get(market::WSOL).copied();

    let mut by_trader: HashMap<String, Vec<Trade>> = HashMap::new();
    for (trader, delta) in &swaps {
        if let Some(t) = market::classify(delta) {
            let mut t = wallets::value(t, &sol);
            if t.usd.is_none() && t.quote == market::Quote::SOL {
                t.usd = live_sol.map(|p| p * t.quote_amount);
            }
            by_trader.entry(trader.clone()).or_default().push(t);
        }
    }

    let mut promotions_left: i64 = state.discovery.promote_per_day
        - sqlx::query_scalar::<_, i64>("SELECT count(*) FROM wallets WHERE origin = 'discovered' AND created_at > now() - interval '1 day'")
            .fetch_one(&state.db).await?;
    for (trader, trades) in by_trader {
        r.trades += trades.len();
        let fresh = wallets::observe(state, &trader, &trades, "discovery").await?;
        r.new_trades += fresh.len();
        if !fresh.is_empty() {
            // A followed leader's trade caught here still reaches its agents (once: observe dedupes).
            crate::paper::on_leader_trades(state, &trader, &fresh).await;
        }
        let big = trades.iter().filter_map(|t| t.usd).fold(0.0f64, f64::max) >= state.discovery.promote_min_usd;
        if big && promotions_left > 0 {
            let added = sqlx::query("INSERT INTO wallets (address, origin) VALUES ($1, 'discovered') ON CONFLICT DO NOTHING")
                .bind(&trader).execute(&state.db).await?.rows_affected();
            if added > 0 {
                promotions_left -= 1;
                r.promoted += 1;
                tracing::info!(wallet = %trader, "discovered a wallet trading over ${:.0}", state.discovery.promote_min_usd);
            }
        }
    }
    Ok(())
}
