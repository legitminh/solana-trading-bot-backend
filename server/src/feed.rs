//! What the server sees of the market: the public feed (trades by wallets that
//! meet the default rule) and the admin view of every tracked trade, with the
//! reason each one is or is not shown.

use crate::auth::AdminUser;
use crate::error::{ApiError, ApiResult};
use crate::market::{ENHANCED_CALLS, RPC_CALLS};
use crate::wallets::{qualifies_sql, Paged, RULE_MIN_ROI, RULE_MIN_VOLUME, RULE_WINDOW};
use crate::AppState;
use axum::extract::{Path, Query, State};
use axum::Json;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::str::FromStr;
use std::sync::atomic::Ordering;
use std::sync::OnceLock;
use std::time::Instant;

static STARTED: OnceLock<Instant> = OnceLock::new();
pub fn mark_start() {
    STARTED.get_or_init(Instant::now);
}

#[derive(Serialize, sqlx::FromRow)]
pub struct FeedRow {
    signature: String,
    wallet: String,
    label: Option<String>,
    ts: DateTime<Utc>,
    side: String,
    mint: String,
    token_amount: f64,
    usd: Option<f64>,
    roi: Option<f64>,
    volume_usd: Option<f64>,
    pnl_usd: Option<f64>,
}

#[derive(Deserialize)]
pub struct FeedQuery {
    limit: Option<i64>,
}

/// Newest trades by wallets that meet the default rule (last 7 days).
pub async fn public_feed(State(state): State<AppState>, Query(q): Query<FeedQuery>) -> ApiResult<Json<Vec<FeedRow>>> {
    let rows: Vec<FeedRow> = sqlx::query_as(&format!(
        "SELECT m.signature, m.wallet, w.label, m.ts, m.side, m.mint, m.token_amount, m.usd, s.roi, s.volume_usd, s.pnl_usd
         FROM market_trades m
         JOIN wallets w ON w.address = m.wallet AND w.sync_state = 'ready'
         JOIN wallet_stats s ON s.wallet = m.wallet AND s.window_days = {RULE_WINDOW}
         WHERE m.ts > now() - interval '7 days' AND {}
         ORDER BY m.ts DESC LIMIT $1", qualifies_sql()
    )).bind(q.limit.unwrap_or(30).clamp(1, 100)).fetch_all(&state.db).await?;
    Ok(Json(rows))
}

#[derive(Serialize, sqlx::FromRow)]
pub struct AdminTrade {
    signature: String,
    wallet: String,
    label: Option<String>,
    origin: Option<String>,
    sync_state: Option<String>,
    ts: DateTime<Utc>,
    seen_at: DateTime<Utc>,
    source: String,
    side: String,
    mint: String,
    token_amount: f64,
    quote: String,
    quote_amount: f64,
    usd: Option<f64>,
    roi: Option<f64>,
    volume_usd: Option<f64>,
    full_history: Option<bool>,
    /// Why the trade is not shown on the home screen; null when it is.
    reason: Option<String>,
}

#[derive(Deserialize)]
pub struct AdminTradesQuery {
    page: Option<i64>,
    per_page: Option<i64>,
    /// all | shown | hidden
    show: Option<String>,
    /// discovery | watch | follow
    source: Option<String>,
    wallet: Option<String>,
    min_usd: Option<f64>,
}

fn reason_sql() -> String {
    format!(
        "CASE WHEN w.address IS NULL THEN 'wallet not tracked'
              WHEN w.sync_state IN ('pending', 'syncing') THEN 'history loading'
              WHEN w.sync_state = 'error' THEN 'history could not be read'
              WHEN s.wallet IS NULL THEN 'no stats yet'
              WHEN NOT s.full_history THEN 'younger than {RULE_WINDOW} days'
              WHEN s.roi IS NULL OR s.roi < {RULE_MIN_ROI} THEN 'return under {}%'
              WHEN s.volume_usd < {RULE_MIN_VOLUME} THEN 'volume under ${}'
              ELSE NULL END",
        (RULE_MIN_ROI * 100.0).round(),
        RULE_MIN_VOLUME.round()
    )
}

/// Every trade the server has observed, newest first, with why each is or is not shown.
pub async fn admin_trades(State(state): State<AppState>, AdminUser(_): AdminUser, Query(q): Query<AdminTradesQuery>) -> ApiResult<Json<Paged<AdminTrade>>> {
    let per_page = q.per_page.unwrap_or(50).clamp(10, 200);
    let page = q.page.unwrap_or(1).max(1);
    let inner = format!(
        "SELECT m.signature, m.wallet, w.label, w.origin, w.sync_state, m.ts, m.seen_at, m.source, m.side, m.mint, m.token_amount,
                m.quote, m.quote_amount, m.usd, s.roi, s.volume_usd, s.full_history, {} AS reason
         FROM market_trades m
         LEFT JOIN wallets w ON w.address = m.wallet
         LEFT JOIN wallet_stats s ON s.wallet = m.wallet AND s.window_days = {RULE_WINDOW}",
        reason_sql()
    );
    let filters = "($1::text IS NULL OR ($1 = 'shown' AND reason IS NULL) OR ($1 = 'hidden' AND reason IS NOT NULL) OR $1 = 'all')
                   AND ($2::text IS NULL OR source = $2)
                   AND ($3::text IS NULL OR wallet ILIKE $3 OR label ILIKE $3)
                   AND ($4::float8 IS NULL OR usd >= $4)";
    let wallet = q.wallet.as_deref().map(str::trim).filter(|w| !w.is_empty()).map(|w| format!("%{}%", w.replace('%', "")));
    let source = q.source.filter(|s| ["discovery", "watch", "follow"].contains(&s.as_str()));
    let show = q.show.filter(|s| ["all", "shown", "hidden"].contains(&s.as_str()));
    let total: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM ({inner}) t WHERE {filters}"))
        .bind(&show).bind(&source).bind(&wallet).bind(q.min_usd).fetch_one(&state.db).await?;
    let items: Vec<AdminTrade> = sqlx::query_as(&format!("SELECT * FROM ({inner}) t WHERE {filters} ORDER BY ts DESC LIMIT $5 OFFSET $6"))
        .bind(&show).bind(&source).bind(&wallet).bind(q.min_usd).bind(per_page).bind((page - 1) * per_page)
        .fetch_all(&state.db).await?;
    Ok(Json(Paged { items, total, page, per_page, excluded_young: None }))
}

#[derive(Serialize, sqlx::FromRow)]
pub struct RunRow {
    at: DateTime<Utc>,
    program: String,
    fetched: i32,
    trades: i32,
    new_trades: i32,
    promoted: i32,
    error: Option<String>,
}

pub async fn admin_stats(State(state): State<AppState>, AdminUser(_): AdminUser) -> ApiResult<Json<serde_json::Value>> {
    let count = |sql: String| {
        let db = state.db.clone();
        async move { sqlx::query_scalar::<_, i64>(&sql).fetch_one(&db).await }
    };
    let trades_total = count("SELECT count(*) FROM market_trades".into()).await?;
    let trades_day = count("SELECT count(*) FROM market_trades WHERE seen_at > now() - interval '1 day'".into()).await?;
    let shown_day = count(format!(
        "SELECT count(*) FROM market_trades m JOIN wallets w ON w.address = m.wallet AND w.sync_state = 'ready'
         JOIN wallet_stats s ON s.wallet = m.wallet AND s.window_days = {RULE_WINDOW}
         WHERE m.seen_at > now() - interval '1 day' AND {}", qualifies_sql()
    )).await?;
    let traders_day = count("SELECT count(DISTINCT wallet) FROM market_trades WHERE seen_at > now() - interval '1 day'".into()).await?;
    let wallets: Vec<(String, String, i64)> = sqlx::query_as("SELECT origin, sync_state, count(*) FROM wallets GROUP BY 1, 2 ORDER BY 1, 2")
        .fetch_all(&state.db).await?;
    let qualifying = count(format!(
        "SELECT count(*) FROM wallets w JOIN wallet_stats s ON s.wallet = w.address AND s.window_days = {RULE_WINDOW}
         WHERE w.sync_state = 'ready' AND {}", qualifies_sql()
    )).await?;
    let runs: Vec<RunRow> = sqlx::query_as("SELECT at, program, fetched, trades, new_trades, promoted, error FROM discovery_runs ORDER BY id DESC LIMIT 10")
        .fetch_all(&state.db).await?;

    let hours = STARTED.get().map_or(0.0, |t| t.elapsed().as_secs_f64() / 3600.0).max(1.0 / 60.0);
    let enhanced = ENHANCED_CALLS.load(Ordering::Relaxed);
    let rpc = RPC_CALLS.load(Ordering::Relaxed);
    let d = &state.discovery;
    Ok(Json(serde_json::json!({
        "trades": { "total": trades_total, "last_day": trades_day, "shown_last_day": shown_day, "traders_last_day": traders_day },
        "wallets": wallets.into_iter().map(|(origin, state, n)| serde_json::json!({ "origin": origin, "state": state, "count": n })).collect::<Vec<_>>(),
        "qualifying_wallets": qualifying,
        "runs": runs,
        "usage": {
            "source": state.history.name(),
            "since_hours": hours,
            "enhanced_calls": enhanced,
            "rpc_calls": rpc,
            // Helius: ~100 credits per Enhanced Transactions call, ~1 per RPC call.
            "credits_used": enhanced * 100 + rpc,
            // A pace from minutes of data would mislead, so it waits for an hour.
            "credits_per_day_estimate": (hours >= 1.0).then(|| ((enhanced as f64 * 100.0 + rpc as f64) / hours * 24.0).round()),
        },
        "settings": {
            "discovery_every_secs": d.every_secs,
            "programs": d.programs,
            "promote_min_usd": d.promote_min_usd,
            "promote_per_day": d.promote_per_day,
            "watch_every_secs": std::env::var("WATCH_SECS").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(120),
            "rule": crate::wallets::default_rule(),
        },
    })))
}

pub async fn admin_run_discovery(State(state): State<AppState>, AdminUser(_): AdminUser) -> ApiResult<Json<Vec<crate::discovery::RunResult>>> {
    let mut out = Vec::new();
    for program in state.discovery.programs.clone() {
        out.push(crate::discovery::run_once(&state, &program).await);
    }
    Ok(Json(out))
}

pub async fn admin_track(State(state): State<AppState>, AdminUser(user): AdminUser, Path(address): Path<String>) -> ApiResult<Json<serde_json::Value>> {
    if solana_sdk::pubkey::Pubkey::from_str(&address).is_err() {
        return Err(ApiError::BadRequest("that is not a Solana address".into()));
    }
    let added = sqlx::query("INSERT INTO wallets (address, added_by, origin) VALUES ($1, $2, 'user') ON CONFLICT DO NOTHING")
        .bind(&address).bind(user).execute(&state.db).await?.rows_affected();
    Ok(Json(serde_json::json!({ "ok": true, "added": added > 0 })))
}
