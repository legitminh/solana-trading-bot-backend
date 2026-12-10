//! Tracked wallets: history sync, live polling, stats, and the leaderboard API.

use crate::analytics::{window_stats, Coverage, WindowStats};
use crate::auth::AuthUser;
use crate::error::{ApiError, ApiResult};
use crate::market::{self, Quote, Side, Trade};
use crate::AppState;
use anyhow::Result;
use axum::extract::{Path, Query, State};
use axum::Json;
use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::str::FromStr;

pub const WINDOWS: [i32; 3] = [90, 180, 365];

fn history_days() -> i64 {
    std::env::var("HISTORY_DAYS").ok().and_then(|v| v.parse().ok()).unwrap_or(460)
}
fn max_pages() -> usize {
    std::env::var("HISTORY_MAX_PAGES").ok().and_then(|v| v.parse().ok()).unwrap_or(60)
}

// ---------------------------------------------------------------- SOL prices

/// Daily SOL/USD, cached in Postgres and refreshed once a day.
pub async fn sol_prices(state: &AppState) -> BTreeMap<NaiveDate, f64> {
    let rows: Vec<(NaiveDate, f64)> = sqlx::query_as("SELECT day, usd FROM sol_prices ORDER BY day").fetch_all(&state.db).await.unwrap_or_default();
    let stale = rows.last().is_none_or(|(d, _)| *d < Utc::now().date_naive() - Duration::days(1));
    if !stale {
        return rows.into_iter().collect();
    }
    let fetched = match fetch_sol_daily_binance(&state.http).await {
        Ok(v) if !v.is_empty() => Ok(v),
        _ => market::fetch_sol_daily(&state.http, 365).await,
    };
    match fetched {
        Ok(points) => {
            for (day, usd) in &points {
                let _ = sqlx::query("INSERT INTO sol_prices (day, usd) VALUES ($1, $2) ON CONFLICT (day) DO UPDATE SET usd = EXCLUDED.usd")
                    .bind(day).bind(usd).execute(&state.db).await;
            }
            let mut map: BTreeMap<NaiveDate, f64> = rows.into_iter().collect();
            map.extend(points);
            map
        }
        Err(e) => {
            tracing::warn!("SOL price history unavailable: {e:#}");
            rows.into_iter().collect()
        }
    }
}

/// Up to 1000 daily closes from Binance's public market-data mirror (no key, not geo-blocked).
async fn fetch_sol_daily_binance(http: &reqwest::Client) -> Result<Vec<(NaiveDate, f64)>> {
    let base = std::env::var("BINANCE_DATA_URL").unwrap_or_else(|_| "https://data-api.binance.vision".into());
    let v: serde_json::Value = http
        .get(format!("{base}/api/v3/klines?symbol=SOLUSDT&interval=1d&limit=1000"))
        .timeout(std::time::Duration::from_secs(20))
        .send().await?.error_for_status()?.json().await?;
    Ok(v.as_array().into_iter().flatten().filter_map(|k| {
        let day = DateTime::from_timestamp_millis(k[0].as_i64()?)?.date_naive();
        Some((day, k[4].as_str()?.parse().ok()?))
    }).collect())
}

fn sol_on(prices: &BTreeMap<NaiveDate, f64>, day: NaiveDate) -> Option<f64> {
    prices.range(..=day).next_back().map(|(_, p)| *p)
}

pub fn value(mut t: Trade, sol: &BTreeMap<NaiveDate, f64>) -> Trade {
    t.usd = match t.quote {
        Quote::USD => Some(t.quote_amount),
        Quote::SOL => sol_on(sol, t.ts.date_naive()).map(|p| p * t.quote_amount),
    };
    t
}

// ---------------------------------------------------------------- storage

async fn insert_trades(state: &AppState, wallet: &str, trades: &[Trade]) -> Result<usize> {
    let mut n = 0;
    for t in trades {
        let r = sqlx::query(
            "INSERT INTO wallet_trades (wallet, signature, ts, side, mint, token_amount, quote, quote_amount, usd)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) ON CONFLICT DO NOTHING",
        )
        .bind(wallet).bind(&t.signature).bind(t.ts).bind(t.side.as_str()).bind(&t.mint)
        .bind(t.token_amount).bind(if t.quote == Quote::SOL { "SOL" } else { "USD" }).bind(t.quote_amount).bind(t.usd)
        .execute(&state.db).await?;
        n += r.rows_affected() as usize;
    }
    Ok(n)
}

#[derive(sqlx::FromRow)]
struct TradeRow {
    signature: String,
    ts: DateTime<Utc>,
    side: String,
    mint: String,
    token_amount: f64,
    quote: String,
    quote_amount: f64,
    usd: Option<f64>,
}

impl From<TradeRow> for Trade {
    fn from(r: TradeRow) -> Self {
        Trade {
            signature: r.signature, ts: r.ts, side: if r.side == "buy" { Side::Buy } else { Side::Sell }, mint: r.mint,
            token_amount: r.token_amount, quote: if r.quote == "SOL" { Quote::SOL } else { Quote::USD }, quote_amount: r.quote_amount, usd: r.usd,
        }
    }
}

/// Records live trades in market_trades (and in wallet_trades when the wallet is
/// tracked). Returns only trades not seen before, so nothing is signalled twice,
/// even with several server replicas.
pub async fn observe(state: &AppState, wallet: &str, trades: &[Trade], source: &str) -> Result<Vec<Trade>> {
    let mut fresh = Vec::new();
    for t in trades {
        let new: Option<String> = sqlx::query_scalar(
            "INSERT INTO market_trades (signature, wallet, ts, side, mint, token_amount, quote, quote_amount, usd, source)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) ON CONFLICT DO NOTHING RETURNING signature",
        )
        .bind(&t.signature).bind(wallet).bind(t.ts).bind(t.side.as_str()).bind(&t.mint).bind(t.token_amount)
        .bind(if t.quote == Quote::SOL { "SOL" } else { "USD" }).bind(t.quote_amount).bind(t.usd).bind(source)
        .fetch_optional(&state.db).await?;
        if new.is_some() {
            fresh.push(t.clone());
        }
    }
    let tracked: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM wallets WHERE address = $1)").bind(wallet).fetch_one(&state.db).await?;
    if tracked {
        insert_trades(state, wallet, trades).await?;
    }
    fresh.sort_by_key(|t| t.ts);
    Ok(fresh)
}

pub async fn load_trades(state: &AppState, wallet: &str) -> Result<Vec<Trade>> {
    let rows: Vec<TradeRow> = sqlx::query_as(
        "SELECT signature, ts, side, mint, token_amount, quote, quote_amount, usd FROM wallet_trades WHERE wallet = $1 ORDER BY ts, signature",
    ).bind(wallet).fetch_all(&state.db).await?;
    Ok(rows.into_iter().map(Trade::from).collect())
}

pub async fn coverage(state: &AppState, wallet: &str) -> Result<Coverage> {
    let (known_since, covered_from): (Option<DateTime<Utc>>, Option<DateTime<Utc>>) =
        sqlx::query_as("SELECT known_since, covered_from FROM wallets WHERE address = $1").bind(wallet).fetch_one(&state.db).await?;
    Ok(Coverage { known_since, covered_from })
}

/// Current prices for the tokens a wallet still holds, for unrealized PnL.
async fn marks_for(state: &AppState, trades: &[Trade]) -> HashMap<String, f64> {
    let mut held: HashMap<&str, f64> = HashMap::new();
    for t in trades {
        let h = held.entry(&t.mint).or_default();
        *h = match t.side { Side::Buy => *h + t.token_amount, Side::Sell => (*h - t.token_amount).max(0.0) };
    }
    let mints: Vec<String> = held.into_iter().filter(|(_, a)| *a > 0.0).map(|(m, _)| m.to_string()).collect();
    market::current_prices(&state.http, &mints).await
}

pub async fn recompute_stats(state: &AppState, wallet: &str) -> Result<Vec<WindowStats>> {
    let trades = load_trades(state, wallet).await?;
    let cov = coverage(state, wallet).await?;
    let marks = marks_for(state, &trades).await;
    let now = Utc::now();
    let mut out = Vec::new();
    for w in WINDOWS {
        let s = window_stats(&trades, w, now, cov, &marks);
        sqlx::query(
            "INSERT INTO wallet_stats (wallet, window_days, full_history, span_days, pnl_usd, realized_usd, unrealized_usd, volume_usd, roi, trades, closed, win_rate, max_drawdown_usd, profit_factor, computed_at)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14, now())
             ON CONFLICT (wallet, window_days) DO UPDATE SET full_history=$3, span_days=$4, pnl_usd=$5, realized_usd=$6, unrealized_usd=$7,
               volume_usd=$8, roi=$9, trades=$10, closed=$11, win_rate=$12, max_drawdown_usd=$13, profit_factor=$14, computed_at=now()",
        )
        .bind(wallet).bind(w).bind(s.full_history).bind(s.span_days).bind(s.pnl_usd).bind(s.realized_usd).bind(s.unrealized_usd)
        .bind(s.volume_usd).bind(s.roi).bind(s.trades).bind(s.closed).bind(s.win_rate).bind(s.max_drawdown_usd).bind(s.profit_factor)
        .execute(&state.db).await?;
        out.push(s);
    }
    Ok(out)
}

// ---------------------------------------------------------------- sync

/// Fetches up to `HISTORY_DAYS` of swaps, proves the wallet's age, values every
/// trade in USD, and computes its stats.
async fn sync_full(state: &AppState, wallet: &str) -> Result<()> {
    let now = Utc::now();
    let since = now - Duration::days(history_days());
    let sol = sol_prices(state).await;

    let mut trades: Vec<Trade> = Vec::new();
    let mut before: Option<String> = None;
    let mut newest: Option<String> = None;
    let mut exhausted = false;
    for page_no in 0..max_pages() {
        let page = state.history.page(&state.http, wallet, before.as_deref(), Some(since)).await?;
        if page_no == 0 { newest = page.txs.first().map(|t| t.signature.clone()); }
        trades.extend(page.txs.iter().filter(|t| t.ts >= since).filter_map(market::classify).map(|t| value(t, &sol)));
        match page.next_before {
            Some(b) => before = Some(b),
            None => { exhausted = true; break; }
        }
    }
    let oldest = trades.iter().map(|t| t.ts).min();
    // Every swap after `covered_from` is in hand.
    let covered_from = if exhausted { Some(since) } else { oldest };

    // Age: the oldest point at which the wallet provably existed.
    let mut known_since = oldest;
    let probes = [history_days(), 455, 365, 180, 90];
    for days in probes {
        let at = now - Duration::days(days);
        match state.history.active_before(&state.http, wallet, at).await {
            Ok(true) => { known_since = Some(known_since.map_or(at, |k| k.min(at))); break; }
            Ok(false) => {}
            Err(_) => break, // RPC fallback: no probes; oldest fetched swap is the bound
        }
    }

    insert_trades(state, wallet, &trades).await?;
    sqlx::query("UPDATE wallets SET known_since = $2, covered_from = $3, newest_signature = COALESCE($4, newest_signature), sync_state = 'ready', sync_error = NULL, synced_at = now() WHERE address = $1")
        .bind(wallet).bind(known_since).bind(covered_from).bind(newest).execute(&state.db).await?;
    recompute_stats(state, wallet).await?;
    tracing::info!(wallet, trades = trades.len(), exhausted, source = state.history.name(), "wallet synced");
    Ok(())
}

/// Swaps not seen before, oldest first. A 1-credit signature check runs first,
/// so a quiet wallet costs almost nothing to watch.
pub async fn poll_new(state: &AppState, wallet: &str, source: &str) -> Result<Vec<Trade>> {
    let (newest, last_seen): (Option<String>, Option<String>) =
        sqlx::query_as("SELECT newest_signature, last_seen_signature FROM wallets WHERE address = $1").bind(wallet).fetch_one(&state.db).await?;
    let latest = state.history.latest_signature(&state.http, wallet).await?;
    if latest.is_none() || latest == last_seen {
        return Ok(vec![]);
    }
    let sol = sol_prices(state).await;
    let mut fresh: Vec<Trade> = Vec::new();
    let mut before: Option<String> = None;
    let mut first_sig: Option<String> = None;
    'pages: for _ in 0..5 {
        let page = state.history.page(&state.http, wallet, before.as_deref(), Some(Utc::now() - Duration::days(2))).await?;
        for tx in &page.txs {
            if first_sig.is_none() { first_sig = Some(tx.signature.clone()); }
            if Some(&tx.signature) == newest.as_ref() { break 'pages; }
            if let Some(t) = market::classify(tx) {
                // Today's SOL trades use the live SOL price if today's close is not in yet.
                fresh.push(value(t, &sol));
            }
        }
        match page.next_before { Some(b) => before = Some(b), None => break }
    }
    if fresh.iter().any(|t| t.usd.is_none()) {
        let live = market::current_prices(&state.http, &[market::WSOL.to_string()]).await;
        if let Some(p) = live.get(market::WSOL) {
            for t in fresh.iter_mut().filter(|t| t.usd.is_none() && t.quote == Quote::SOL) { t.usd = Some(t.quote_amount * p); }
        }
    }
    sqlx::query("UPDATE wallets SET newest_signature = COALESCE($2, newest_signature), last_seen_signature = $3 WHERE address = $1")
        .bind(wallet).bind(first_sig).bind(&latest).execute(&state.db).await?;
    observe(state, wallet, &fresh, source).await
}

/// Wallets that meet the default rule now.
async fn qualifying(state: &AppState) -> Vec<String> {
    sqlx::query_scalar(&format!(
        "SELECT w.address FROM wallets w JOIN wallet_stats s ON s.wallet = w.address AND s.window_days = {RULE_WINDOW}
         WHERE w.sync_state = 'ready' AND {}", qualifies_sql()
    )).fetch_all(&state.db).await.unwrap_or_default()
}

/// Background work: full syncs for new wallets, live polling of followed
/// wallets (feeding paper agents), and an hourly stats refresh.
pub fn spawn_workers(state: AppState) {
    let s = state.clone();
    tokio::spawn(async move {
        loop {
            let next: Option<(String,)> = sqlx::query_as(
                "UPDATE wallets SET sync_state = 'syncing' WHERE address = (
                    SELECT address FROM wallets WHERE sync_state = 'pending' ORDER BY created_at LIMIT 1 FOR UPDATE SKIP LOCKED)
                 RETURNING address",
            ).fetch_optional(&s.db).await.unwrap_or(None);
            match next {
                Some((w,)) => {
                    if let Err(e) = sync_full(&s, &w).await {
                        tracing::warn!(wallet = %w, "sync failed: {e:#}");
                        let _ = sqlx::query("UPDATE wallets SET sync_state = 'error', sync_error = $2 WHERE address = $1").bind(&w).bind(format!("{e:#}")).execute(&s.db).await;
                    }
                }
                None => tokio::time::sleep(std::time::Duration::from_secs(3)).await,
            }
        }
    });

    let s = state.clone();
    tokio::spawn(async move {
        let secs = std::env::var("POLL_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(20);
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(secs));
        loop {
            tick.tick().await;
            let followed: Vec<(String,)> = sqlx::query_as(
                "SELECT DISTINCT l->>'wallet' FROM agents, jsonb_array_elements(copy_config->'leaders') l
                 JOIN wallets w ON w.address = l->>'wallet' AND w.sync_state = 'ready'
                 WHERE agents.kind = 'copy' AND agents.status = 'running'",
            ).fetch_all(&s.db).await.unwrap_or_default();
            for (w,) in followed {
                match poll_new(&s, &w, "follow").await {
                    Ok(trades) if !trades.is_empty() => crate::paper::on_leader_trades(&s, &w, &trades).await,
                    Ok(_) => {}
                    Err(e) => tracing::warn!(wallet = %w, "poll failed: {e:#}"),
                }
            }
        }
    });

    // Listen to every wallet that meets the default rule, for the home-screen feed.
    let s = state.clone();
    tokio::spawn(async move {
        let secs = std::env::var("WATCH_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(120u64);
        if secs == 0 { return; }
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(secs));
        loop {
            tick.tick().await;
            for w in qualifying(&s).await {
                match poll_new(&s, &w, "watch").await {
                    // A watched wallet may also lead an agent: let any follower act.
                    Ok(trades) if !trades.is_empty() => crate::paper::on_leader_trades(&s, &w, &trades).await,
                    Ok(_) => {}
                    Err(e) => tracing::warn!(wallet = %w, "watch failed: {e:#}"),
                }
            }
        }
    });

    // Keep market_trades to a window (default 30 days).
    let s = state.clone();
    tokio::spawn(async move {
        let days = std::env::var("MARKET_TRADES_DAYS").ok().and_then(|v| v.parse().ok()).unwrap_or(30i32);
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(3600));
        loop {
            tick.tick().await;
            let _ = sqlx::query("DELETE FROM market_trades WHERE ts < now() - make_interval(days => $1)").bind(days).execute(&s.db).await;
        }
    });

    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(3600));
        loop {
            tick.tick().await;
            let ready: Vec<(String,)> = sqlx::query_as("SELECT address FROM wallets WHERE sync_state = 'ready'").fetch_all(&state.db).await.unwrap_or_default();
            for (w,) in ready {
                if let Err(e) = recompute_stats(&state, &w).await { tracing::warn!(wallet = %w, "stats: {e:#}"); }
            }
        }
    });
}

// ---------------------------------------------------------------- API

#[derive(Serialize, sqlx::FromRow)]
pub struct WalletRow {
    address: String,
    label: Option<String>,
    known_since: Option<DateTime<Utc>>,
    covered_from: Option<DateTime<Utc>>,
    sync_state: String,
    sync_error: Option<String>,
    synced_at: Option<DateTime<Utc>>,
}

#[derive(Deserialize)]
pub struct AddWallet {
    address: String,
    label: Option<String>,
}

fn valid_address(a: &str) -> bool {
    solana_sdk::pubkey::Pubkey::from_str(a).is_ok()
}

pub async fn add(State(state): State<AppState>, AuthUser(user): AuthUser, Json(body): Json<AddWallet>) -> ApiResult<Json<WalletRow>> {
    let address = body.address.trim().to_string();
    if !valid_address(&address) {
        return Err(ApiError::BadRequest("that is not a Solana address".into()));
    }
    let label = body.label.map(|l| l.trim().chars().take(40).collect::<String>()).filter(|l| !l.is_empty());
    sqlx::query("INSERT INTO wallets (address, label, added_by) VALUES ($1, $2, $3) ON CONFLICT (address) DO UPDATE SET label = COALESCE(wallets.label, EXCLUDED.label)")
        .bind(&address).bind(label).bind(user).execute(&state.db).await?;
    get_row(&state, &address).await.map(Json)
}

async fn get_row(state: &AppState, address: &str) -> ApiResult<WalletRow> {
    sqlx::query_as("SELECT address, label, known_since, covered_from, sync_state, sync_error, synced_at FROM wallets WHERE address = $1")
        .bind(address).fetch_optional(&state.db).await?.ok_or(ApiError::NotFound)
}

pub async fn resync(State(state): State<AppState>, AuthUser(_): AuthUser, Path(address): Path<String>) -> ApiResult<Json<WalletRow>> {
    sqlx::query("UPDATE wallets SET sync_state = 'pending' WHERE address = $1 AND sync_state <> 'syncing'").bind(&address).execute(&state.db).await?;
    get_row(&state, &address).await.map(Json)
}

#[derive(Deserialize)]
pub struct BoardQuery {
    window: Option<i32>,
    full: Option<bool>,
    rank: Option<String>,
    min_trades: Option<i32>,
    min_win_rate: Option<f64>,
    /// Minimum return on capital over the window (0.2 = 20%).
    min_roi: Option<f64>,
    /// Minimum traded volume over the window, USD.
    min_volume: Option<f64>,
    q: Option<String>,
    page: Option<i64>,
    per_page: Option<i64>,
}

/// The rule the public leaderboard uses: a full year of history, at least
/// 20% return on the capital put to work, over $10k traded, ranked by volume.
pub const RULE_WINDOW: i32 = 365;
pub const RULE_MIN_ROI: f64 = 0.2;
pub const RULE_MIN_VOLUME: f64 = 10_000.0;

pub fn default_rule() -> serde_json::Value {
    serde_json::json!({ "window": RULE_WINDOW, "full": true, "min_roi": RULE_MIN_ROI, "min_volume": RULE_MIN_VOLUME, "rank": "volume", "min_trades": 0, "min_win_rate": 0.0 })
}

/// SQL condition on `wallet_stats s` (window RULE_WINDOW) for wallets that meet the default rule.
pub fn qualifies_sql() -> String {
    format!("(s.full_history AND s.roi >= {RULE_MIN_ROI} AND s.volume_usd >= {RULE_MIN_VOLUME})")
}

#[derive(Serialize, sqlx::FromRow)]
pub struct BoardRow {
    address: String,
    label: Option<String>,
    sync_state: String,
    known_since: Option<DateTime<Utc>>,
    full_history: Option<bool>,
    span_days: Option<f64>,
    pnl_usd: Option<f64>,
    realized_usd: Option<f64>,
    unrealized_usd: Option<f64>,
    volume_usd: Option<f64>,
    roi: Option<f64>,
    trades: Option<i32>,
    win_rate: Option<f64>,
    max_drawdown_usd: Option<f64>,
    profit_factor: Option<f64>,
}

#[derive(Serialize)]
pub struct Paged<T> {
    pub items: Vec<T>,
    pub total: i64,
    pub page: i64,
    pub per_page: i64,
    /// Wallets left out by the full-history rule on this page's filters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub excluded_young: Option<i64>,
}

/// Ranked wallets for one window, with filters. Wallets still syncing are
/// listed last (unranked) only when no filter excludes them.
pub async fn leaderboard(State(state): State<AppState>, Query(q): Query<BoardQuery>) -> ApiResult<Json<Paged<BoardRow>>> {
    let window = q.window.filter(|w| WINDOWS.contains(w)).unwrap_or(180);
    let order = match q.rank.as_deref() {
        Some("roi") => "s.roi", Some("win_rate") => "s.win_rate", Some("profit_factor") => "s.profit_factor",
        Some("volume") => "s.volume_usd", _ => "s.pnl_usd",
    };
    let per_page = q.per_page.unwrap_or(20).clamp(5, 100);
    let page = q.page.unwrap_or(1).max(1);
    let full = q.full.unwrap_or(false);
    let search = q.q.as_deref().map(|s| format!("%{}%", s.trim().replace('%', "")));
    let filters = "($2 = false OR s.full_history) AND COALESCE(s.trades, 0) >= $3 AND COALESCE(s.win_rate, 0) >= $4
                   AND ($5::text IS NULL OR w.address ILIKE $5 OR w.label ILIKE $5)
                   AND ($6::float8 IS NULL OR s.roi >= $6) AND ($7::float8 IS NULL OR s.volume_usd >= $7)
                   AND (s.wallet IS NOT NULL OR ($3 = 0 AND $4 = 0 AND $2 = false AND $6::float8 IS NULL AND $7::float8 IS NULL))";
    let from = "FROM wallets w LEFT JOIN wallet_stats s ON s.wallet = w.address AND s.window_days = $1";
    let total: i64 = sqlx::query_scalar(&format!("SELECT count(*) {from} WHERE {filters}"))
        .bind(window).bind(full).bind(q.min_trades.unwrap_or(0)).bind(q.min_win_rate.unwrap_or(0.0)).bind(&search)
        .bind(q.min_roi).bind(q.min_volume)
        .fetch_one(&state.db).await?;
    let items: Vec<BoardRow> = sqlx::query_as(&format!(
        "SELECT w.address, w.label, w.sync_state, w.known_since, s.full_history, s.span_days, s.pnl_usd, s.realized_usd, s.unrealized_usd,
                s.volume_usd, s.roi, s.trades, s.win_rate, s.max_drawdown_usd, s.profit_factor
         {from} WHERE {filters} ORDER BY {order} DESC NULLS LAST, w.created_at LIMIT $8 OFFSET $9"
    ))
    .bind(window).bind(full).bind(q.min_trades.unwrap_or(0)).bind(q.min_win_rate.unwrap_or(0.0)).bind(&search)
    .bind(q.min_roi).bind(q.min_volume)
    .bind(per_page).bind((page - 1) * per_page)
    .fetch_all(&state.db).await?;
    let excluded_young = if full {
        Some(sqlx::query_scalar(&format!("SELECT count(*) {from} WHERE s.full_history = false"))
            .bind(window).fetch_one(&state.db).await?)
    } else { None };
    Ok(Json(Paged { items, total, page, per_page, excluded_young }))
}

#[derive(Deserialize)]
pub struct PageQuery {
    pub page: Option<i64>,
    pub per_page: Option<i64>,
}

#[derive(Serialize, sqlx::FromRow)]
pub struct StatsRow {
    window_days: i32,
    full_history: bool,
    span_days: f64,
    pnl_usd: f64,
    realized_usd: f64,
    unrealized_usd: f64,
    volume_usd: f64,
    roi: Option<f64>,
    trades: i32,
    closed: i32,
    win_rate: Option<f64>,
    max_drawdown_usd: f64,
    profit_factor: Option<f64>,
    computed_at: DateTime<Utc>,
}

#[derive(Serialize)]
pub struct WalletDetail {
    wallet: WalletRow,
    stats: Vec<StatsRow>,
    trades: Paged<Trade>,
    history_source: &'static str,
}

pub async fn detail(State(state): State<AppState>, Path(address): Path<String>, Query(q): Query<PageQuery>) -> ApiResult<Json<WalletDetail>> {
    let wallet = get_row(&state, &address).await?;
    let stats: Vec<StatsRow> = sqlx::query_as(
        "SELECT window_days, full_history, span_days, pnl_usd, realized_usd, unrealized_usd, volume_usd, roi, trades, closed, win_rate, max_drawdown_usd, profit_factor, computed_at
         FROM wallet_stats WHERE wallet = $1 ORDER BY window_days",
    ).bind(&address).fetch_all(&state.db).await?;
    let per_page = q.per_page.unwrap_or(25).clamp(5, 100);
    let page = q.page.unwrap_or(1).max(1);
    let total: i64 = sqlx::query_scalar("SELECT count(*) FROM wallet_trades WHERE wallet = $1").bind(&address).fetch_one(&state.db).await?;
    let rows: Vec<TradeRow> = sqlx::query_as(
        "SELECT signature, ts, side, mint, token_amount, quote, quote_amount, usd FROM wallet_trades WHERE wallet = $1 ORDER BY ts DESC LIMIT $2 OFFSET $3",
    ).bind(&address).bind(per_page).bind((page - 1) * per_page).fetch_all(&state.db).await?;
    Ok(Json(WalletDetail {
        wallet,
        stats,
        trades: Paged { items: rows.into_iter().map(Trade::from).collect(), total, page, per_page, excluded_young: None },
        history_source: state.history.name(),
    }))
}
