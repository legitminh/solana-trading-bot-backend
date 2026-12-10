//! Copy agents: configuration, backtests, and live paper trading.
//!
//! Paper trading follows real leaders as they trade and fills at the current
//! Jupiter price (falling back to the leader's own price), plus the agent's
//! slippage and fees. Every decision, including each skipped signal, goes into
//! an append-only ledger. Each entry's hash covers the previous one, and the
//! agent's key signs it, so the record can't be quietly edited or
//! cherry-picked. Anyone can check it with the export and the agent's public key.

use crate::agents::load_owned;
use crate::analytics::Coverage;
use crate::auth::AuthUser;
use crate::backtest::{self, Universe, WalletData};
use crate::copytrade::{median, Book, CopyConfig, Lane, LeaderPick, Position};
use crate::crypto::open_agent_key;
use crate::error::{ApiError, ApiResult};
use crate::live;
use crate::market::{self, Side, Trade};
use crate::networks::Network;
use crate::strategy::{Decision, SignalView};
use crate::wallets::{self, Paged, PageQuery};
use crate::AppState;
use anyhow::Result;
use axum::extract::{Path, Query, State};
use axum::Json;
use chrono::{DateTime, Timelike, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use solana_sdk::pubkey::Pubkey;
use solana_sdk::signature::{Keypair, Signature, Signer};
use std::collections::HashMap;
use std::str::FromStr;
use uuid::Uuid;

const GENESIS: &str = "0000000000000000000000000000000000000000000000000000000000000000";

// ---------------------------------------------------------------- config

pub async fn defaults() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "default": CopyConfig::default(),
        "presets": crate::copytrade::presets().into_iter().map(|(id, title, about, config)| serde_json::json!({ "id": id, "title": title, "about": about, "config": config })).collect::<Vec<_>>(),
        "strategies": crate::strategy::BUILTIN_NAMES.iter().map(|(n, d)| serde_json::json!({ "name": n, "about": d })).collect::<Vec<_>>(),
        "windows": wallets::WINDOWS,
    }))
}

async fn copy_agent(state: &AppState, user: Uuid, id: Uuid) -> ApiResult<(CopyConfig, String, Option<DateTime<Utc>>)> {
    let row: Option<(String, Option<serde_json::Value>, String, Option<DateTime<Utc>>)> =
        sqlx::query_as("SELECT kind, copy_config, status, paper_started_at FROM agents WHERE id = $1 AND user_id = $2")
            .bind(id).bind(user).fetch_optional(&state.db).await?;
    let (kind, cfg, status, started) = row.ok_or(ApiError::NotFound)?;
    if kind != "copy" {
        return Err(ApiError::BadRequest("this is not a copy-trading agent".into()));
    }
    let cfg = cfg.and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default();
    Ok((cfg, status, started))
}

pub async fn save_config(State(state): State<AppState>, AuthUser(user): AuthUser, Path(id): Path<Uuid>, Json(cfg): Json<CopyConfig>) -> ApiResult<Json<CopyConfig>> {
    let (_, status, _) = copy_agent(&state, user, id).await?;
    if status == "running" {
        return Err(ApiError::Conflict("stop paper trading before changing the rules".into()));
    }
    cfg.validate().map_err(ApiError::BadRequest)?;
    sqlx::query("UPDATE agents SET copy_config = $2 WHERE id = $1").bind(id).bind(serde_json::to_value(&cfg).map_err(anyhow::Error::from)?).execute(&state.db).await?;
    Ok(Json(cfg))
}

#[derive(Deserialize)]
pub struct CheckScript {
    script: String,
}

/// Compiles a script and runs it on sample signals, so users see what it does before saving.
pub async fn check_script(Json(body): Json<CheckScript>) -> Json<serde_json::Value> {
    let strat = match crate::strategy::ScriptStrategy::compile(&body.script) {
        Ok(s) => s,
        Err(e) => return Json(serde_json::json!({ "ok": false, "error": e })),
    };
    let runs: Vec<serde_json::Value> = crate::strategy::samples()
        .into_iter()
        .map(|(s, b)| {
            let default = match s.side { Side::Buy => Decision::Buy { usd: 25.0 }, Side::Sell => Decision::Sell { fraction: s.leader_sell_fraction } };
            let out = strat.run(&s, &b, &default);
            serde_json::json!({ "signal": s, "book": b, "default": default, "result": out.as_ref().ok(), "error": out.err() })
        })
        .collect();
    let ok = runs.iter().all(|r| r["error"].is_null());
    Json(serde_json::json!({ "ok": ok, "runs": runs }))
}

// ---------------------------------------------------------------- backtest

pub async fn load_universe(state: &AppState) -> Result<Universe> {
    let addrs: Vec<(String,)> = sqlx::query_as("SELECT address FROM wallets WHERE sync_state = 'ready'").fetch_all(&state.db).await?;
    let mut ws = Vec::new();
    for (a,) in addrs {
        let trades = wallets::load_trades(state, &a).await?;
        let coverage: Coverage = wallets::coverage(state, &a).await?;
        ws.push(WalletData { address: a, trades, coverage });
    }
    Ok(Universe::new(ws, wallets::sol_prices(state).await))
}

#[derive(Deserialize)]
pub struct BacktestBody {
    test_days: Option<i64>,
    /// Unsaved rules from the editor; falls back to the saved config.
    config: Option<CopyConfig>,
}

pub async fn run_backtest(State(state): State<AppState>, AuthUser(user): AuthUser, Path(id): Path<Uuid>, Json(body): Json<BacktestBody>) -> ApiResult<Json<serde_json::Value>> {
    let (saved, _, _) = copy_agent(&state, user, id).await?;
    let cfg = body.config.unwrap_or(saved);
    cfg.validate().map_err(ApiError::BadRequest)?;
    let test_days = body.test_days.unwrap_or(90).clamp(14, 365);
    let universe = load_universe(&state).await?;
    let cfg2 = cfg.clone();
    let result = tokio::task::spawn_blocking(move || backtest::walk_forward(&universe, &cfg2, test_days, Utc::now()))
        .await.map_err(anyhow::Error::from)?;
    let result = serde_json::to_value(&result).map_err(anyhow::Error::from)?;
    sqlx::query("INSERT INTO backtests (id, agent_id, config, result) VALUES ($1, $2, $3, $4)")
        .bind(Uuid::new_v4()).bind(id).bind(serde_json::to_value(&cfg).map_err(anyhow::Error::from)?).bind(&result)
        .execute(&state.db).await?;
    Ok(Json(result))
}

pub async fn latest_backtest(State(state): State<AppState>, AuthUser(user): AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<serde_json::Value>> {
    copy_agent(&state, user, id).await?;
    let row: Option<(DateTime<Utc>, serde_json::Value, serde_json::Value)> =
        sqlx::query_as("SELECT created_at, config, result FROM backtests WHERE agent_id = $1 ORDER BY created_at DESC LIMIT 1")
            .bind(id).fetch_optional(&state.db).await?;
    Ok(Json(match row {
        Some((at, config, result)) => serde_json::json!({ "created_at": at, "config": config, "result": result }),
        None => serde_json::Value::Null,
    }))
}

// ---------------------------------------------------------------- ledger

#[derive(Default)]
struct Entry<'a> {
    kind: &'a str,
    leader: Option<&'a str>,
    leader_signature: Option<&'a str>,
    mint: Option<&'a str>,
    token_amount: Option<f64>,
    usd: Option<f64>,
    fee_usd: Option<f64>,
    price_usd: Option<f64>,
    price_source: Option<&'a str>,
    note: Option<String>,
    /// The network the entry happened on (default "paper").
    network: Option<&'a str>,
    /// The agent's own transaction, for fills on a chain.
    tx_signature: Option<&'a str>,
}

fn opt(v: Option<f64>) -> String { v.map(|x| format!("{x:.9}")).unwrap_or_default() }

/// The exact bytes a version 1 entry's hash covers. Documented in docs/PROOF.md.
#[allow(clippy::too_many_arguments)]
pub fn canonical(seq: i64, agent: &Uuid, ts: DateTime<Utc>, kind: &str, leader: &str, lsig: &str, mint: &str, amount: Option<f64>, usd: Option<f64>, fee: Option<f64>, price: Option<f64>, source: &str, note: &str, prev: &str) -> String {
    format!("{seq}|{agent}|{}|{kind}|{leader}|{lsig}|{mint}|{}|{}|{}|{}|{source}|{note}|{prev}", ts.timestamp_millis(), opt(amount), opt(usd), opt(fee), opt(price))
}

/// Version 2 appends the network and the agent's own transaction to version 1.
pub fn canonical_v2(v1: &str, network: &str, tx: &str) -> String {
    format!("{v1}|{network}|{tx}")
}

/// Current entries are written as version 2.
const LEDGER_VERSION: i16 = 2;

async fn append(tx: &mut sqlx::PgConnection, agent: &Uuid, key: &Keypair, e: Entry<'_>) -> Result<()> {
    let last: Option<(i64, String)> = sqlx::query_as("SELECT seq, hash FROM paper_ledger WHERE agent_id = $1 ORDER BY seq DESC LIMIT 1").bind(agent).fetch_optional(&mut *tx).await?;
    let (seq, prev) = last.map_or((1, GENESIS.to_string()), |(s, h)| (s + 1, h));
    // Millisecond precision, as stored and hashed.
    let ts = DateTime::from_timestamp_millis(Utc::now().timestamp_millis()).unwrap();
    let note = e.note.unwrap_or_default();
    // Entries happen on the agent's current network unless they say otherwise (a promotion names its target).
    let current: String = match e.network {
        Some(n) => n.to_string(),
        None => sqlx::query_scalar("SELECT network FROM agents WHERE id = $1").bind(agent).fetch_one(&mut *tx).await?,
    };
    let network = current.as_str();
    let v1 = canonical(seq, agent, ts, e.kind, e.leader.unwrap_or(""), e.leader_signature.unwrap_or(""), e.mint.unwrap_or(""), e.token_amount, e.usd, e.fee_usd, e.price_usd, e.price_source.unwrap_or(""), &note, &prev);
    let body = canonical_v2(&v1, network, e.tx_signature.unwrap_or(""));
    let hash = hex::encode(Sha256::digest(body.as_bytes()));
    let sig = key.sign_message(hash.as_bytes());
    sqlx::query(
        "INSERT INTO paper_ledger (seq, agent_id, ts, kind, leader, leader_signature, mint, token_amount, usd, fee_usd, price_usd, price_source, note, prev_hash, hash, agent_signature, network, tx_signature, version)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19)",
    )
    .bind(seq).bind(agent).bind(ts).bind(e.kind).bind(e.leader).bind(e.leader_signature).bind(e.mint).bind(e.token_amount)
    .bind(e.usd).bind(e.fee_usd).bind(e.price_usd).bind(e.price_source).bind(&note).bind(&prev).bind(&hash).bind(sig.to_string())
    .bind(network).bind(e.tx_signature).bind(LEDGER_VERSION)
    .execute(&mut *tx).await?;
    Ok(())
}

#[derive(Serialize, Deserialize, sqlx::FromRow, Clone)]
pub struct LedgerRow {
    seq: i64,
    ts: DateTime<Utc>,
    kind: String,
    leader: Option<String>,
    leader_signature: Option<String>,
    mint: Option<String>,
    token_amount: Option<f64>,
    usd: Option<f64>,
    fee_usd: Option<f64>,
    price_usd: Option<f64>,
    price_source: Option<String>,
    note: Option<String>,
    prev_hash: String,
    hash: String,
    agent_signature: String,
    network: String,
    tx_signature: Option<String>,
    version: i16,
}

const LEDGER_COLS: &str = "seq, ts, kind, leader, leader_signature, mint, token_amount, usd, fee_usd, price_usd, price_source, note, prev_hash, hash, agent_signature, network, tx_signature, version";

pub async fn ledger(State(state): State<AppState>, AuthUser(user): AuthUser, Path(id): Path<Uuid>, Query(q): Query<PageQuery>) -> ApiResult<Json<Paged<LedgerRow>>> {
    copy_agent(&state, user, id).await?;
    let per_page = q.per_page.unwrap_or(25).clamp(5, 200);
    let page = q.page.unwrap_or(1).max(1);
    let total: i64 = sqlx::query_scalar("SELECT count(*) FROM paper_ledger WHERE agent_id = $1").bind(id).fetch_one(&state.db).await?;
    let items: Vec<LedgerRow> = sqlx::query_as(&format!("SELECT {LEDGER_COLS} FROM paper_ledger WHERE agent_id = $1 ORDER BY seq DESC LIMIT $2 OFFSET $3"))
        .bind(id).bind(per_page).bind((page - 1) * per_page).fetch_all(&state.db).await?;
    Ok(Json(Paged { items, total, page, per_page, excluded_young: None }))
}

/// Recomputes every hash and checks every signature against the agent's public key.
pub fn verify_chain(agent: &Uuid, pubkey: &str, rows: &[LedgerRow]) -> (bool, Option<i64>, String) {
    let Ok(pk) = solana_sdk::pubkey::Pubkey::from_str(pubkey) else { return (false, None, "bad public key".into()) };
    let mut prev = GENESIS.to_string();
    for (i, r) in rows.iter().enumerate() {
        if r.seq != i as i64 + 1 { return (false, Some(r.seq), "a sequence number is missing".into()); }
        if r.prev_hash != prev { return (false, Some(r.seq), "the chain is broken: prev_hash does not match".into()); }
        let v1 = canonical(r.seq, agent, r.ts, &r.kind, r.leader.as_deref().unwrap_or(""), r.leader_signature.as_deref().unwrap_or(""), r.mint.as_deref().unwrap_or(""), r.token_amount, r.usd, r.fee_usd, r.price_usd, r.price_source.as_deref().unwrap_or(""), r.note.as_deref().unwrap_or(""), &r.prev_hash);
        let body = match r.version {
            1 => v1,
            2 => canonical_v2(&v1, &r.network, r.tx_signature.as_deref().unwrap_or("")),
            v => return (false, Some(r.seq), format!("unknown entry version {v}")),
        };
        let hash = hex::encode(Sha256::digest(body.as_bytes()));
        if hash != r.hash { return (false, Some(r.seq), "an entry was changed after it was written".into()); }
        let ok = Signature::from_str(&r.agent_signature).is_ok_and(|s| s.verify(pk.as_ref(), r.hash.as_bytes()));
        if !ok { return (false, Some(r.seq), "an agent signature does not verify".into()); }
        prev = r.hash.clone();
    }
    (true, None, format!("{} entries verified", rows.len()))
}

async fn all_entries(state: &AppState, id: Uuid) -> Result<Vec<LedgerRow>> {
    Ok(sqlx::query_as(&format!("SELECT {LEDGER_COLS} FROM paper_ledger WHERE agent_id = $1 ORDER BY seq")).bind(id).fetch_all(&state.db).await?)
}

pub async fn verify(State(state): State<AppState>, AuthUser(user): AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<serde_json::Value>> {
    let agent = load_owned(&state, user, id).await?;
    let rows = all_entries(&state, id).await?;
    let (ok, bad_seq, message) = verify_chain(&id, &agent.pubkey, &rows);
    Ok(Json(serde_json::json!({ "ok": ok, "bad_seq": bad_seq, "message": message, "entries": rows.len(), "head": rows.last().map(|r| r.hash.clone()) })))
}

pub async fn export(State(state): State<AppState>, AuthUser(user): AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<serde_json::Value>> {
    let agent = load_owned(&state, user, id).await?;
    let rows = all_entries(&state, id).await?;
    Ok(Json(serde_json::json!({
        "format": "tallyhand-paper-ledger/2",
        "agent_id": id,
        "agent_pubkey": agent.pubkey,
        "canonical": "version 1: seq|agent_id|ts_ms|kind|leader|leader_signature|mint|token_amount|usd|fee_usd|price_usd|price_source|note|prev_hash; version 2: the same, then |network|tx_signature; numbers with 9 decimals, empty when null; hash = hex(sha256(canonical)); agent_signature = ed25519(agent key, hash as UTF-8), base58",
        "genesis_prev_hash": GENESIS,
        "entries": rows,
    })))
}

// ---------------------------------------------------------------- book persistence

async fn load_book(conn: &mut sqlx::PgConnection, id: Uuid) -> Result<Book> {
    let lanes: Vec<(String, f64, f64, f64)> = sqlx::query_as("SELECT leader, weight, budget_usd, cash_usd FROM paper_lanes WHERE agent_id = $1").bind(id).fetch_all(&mut *conn).await?;
    let positions: Vec<(String, String, f64, f64)> = sqlx::query_as("SELECT leader, mint, amount, cost_usd FROM paper_positions WHERE agent_id = $1").bind(id).fetch_all(&mut *conn).await?;
    let (reserve, fees): (f64, f64) = sqlx::query_as("SELECT paper_reserve_usd, paper_fees_usd FROM agents WHERE id = $1").bind(id).fetch_one(&mut *conn).await?;
    let mut book = Book {
        lanes: lanes.into_iter().map(|(l, weight, budget, cash)| (l, Lane { weight, budget, cash, positions: HashMap::new() })).collect(),
        reserve,
        fees,
    };
    for (leader, mint, amount, cost) in positions {
        if let Some(lane) = book.lanes.get_mut(&leader) { lane.positions.insert(mint, Position { amount, cost }); }
    }
    Ok(book)
}

async fn save_book(conn: &mut sqlx::PgConnection, id: Uuid, book: &Book) -> Result<()> {
    sqlx::query("DELETE FROM paper_positions WHERE agent_id = $1").bind(id).execute(&mut *conn).await?;
    for (leader, lane) in &book.lanes {
        sqlx::query("INSERT INTO paper_lanes (agent_id, leader, weight, budget_usd, cash_usd) VALUES ($1,$2,$3,$4,$5)
                     ON CONFLICT (agent_id, leader) DO UPDATE SET cash_usd = $5")
            .bind(id).bind(leader).bind(lane.weight).bind(lane.budget).bind(lane.cash).execute(&mut *conn).await?;
        for (mint, p) in &lane.positions {
            sqlx::query("INSERT INTO paper_positions (agent_id, leader, mint, amount, cost_usd) VALUES ($1,$2,$3,$4,$5)")
                .bind(id).bind(leader).bind(mint).bind(p.amount).bind(p.cost).execute(&mut *conn).await?;
        }
    }
    sqlx::query("UPDATE agents SET paper_reserve_usd = $2, paper_fees_usd = $3 WHERE id = $1").bind(id).bind(book.reserve).bind(book.fees).execute(&mut *conn).await?;
    Ok(())
}

async fn agent_key(state: &AppState, id: Uuid) -> Result<Keypair> {
    let (enc, nonce): (Vec<u8>, Vec<u8>) = sqlx::query_as("SELECT secret_enc, secret_nonce FROM agents WHERE id = $1").bind(id).fetch_one(&state.db).await?;
    open_agent_key(&state.cfg.agent_master_key, &enc, &nonce)
}

// ---------------------------------------------------------------- start / stop

pub async fn start(State(state): State<AppState>, AuthUser(user): AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<serde_json::Value>> {
    let (mut cfg, status, started) = copy_agent(&state, user, id).await?;
    if status == "running" {
        return Err(ApiError::Conflict("already paper trading".into()));
    }
    cfg.validate().map_err(ApiError::BadRequest)?;
    choose_leaders(&state, id, &mut cfg).await?;
    // On a chain the vault must be on, or every signal would be skipped.
    let (network, vault): (String, Option<String>) = sqlx::query_as("SELECT network, vault_address FROM agents WHERE id = $1").bind(id).fetch_one(&state.db).await?;
    if network != "paper" {
        let net = state.nets.for_agent(&network)?;
        let addr = vault.and_then(|v| v.parse().ok()).ok_or_else(|| ApiError::BadRequest(format!("link a {network} vault first")))?;
        let v = net.chain.vault(&addr).await.map_err(ApiError::Internal)?.ok_or_else(|| ApiError::BadRequest("the vault was closed".into()))?;
        if !v.active {
            return Err(ApiError::BadRequest("turn the vault on from your wallet first".into()));
        }
    }
    let key = agent_key(&state, id).await?;
    let mut tx = state.db.begin().await?;
    let fresh = started.is_none();
    if fresh {
        let wallets: Vec<String> = cfg.leaders.iter().map(|l| l.wallet.clone()).collect();
        let book = Book::new(cfg.starting_usd, &cfg.weights_for(&wallets));
        save_book(&mut tx, id, &book).await?;
        let sol = market::current_prices(&state.http, &[market::WSOL.to_string()]).await.get(market::WSOL).copied();
        sqlx::query("UPDATE agents SET paper_started_at = now(), paper_sol_start = $2 WHERE id = $1").bind(id).bind(sol).execute(&mut *tx).await?;
        let rules = hex::encode(Sha256::digest(serde_json::to_vec(&cfg).map_err(anyhow::Error::from)?));
        append(&mut tx, &id, &key, Entry { kind: "start", usd: Some(cfg.starting_usd), price_usd: sol, price_source: Some("jupiter:SOL"), note: Some(format!("rules sha256 {rules}; leaders {}", wallets.join(","))), ..Default::default() }).await?;
    } else {
        append(&mut tx, &id, &key, Entry { kind: "resume", ..Default::default() }).await?;
    }
    sqlx::query("UPDATE agents SET status = 'running' WHERE id = $1").bind(id).execute(&mut *tx).await?;
    tx.commit().await?;
    snapshot(&state, id).await.ok();
    Ok(Json(serde_json::json!({ "ok": true, "leaders": cfg.leaders })))
}

/// No hand-picked leaders: take today's top wallets under the agent's rules and save them.
async fn choose_leaders(state: &AppState, id: Uuid, cfg: &mut CopyConfig) -> ApiResult<()> {
    if !cfg.leaders.is_empty() {
        return Ok(());
    }
    let universe = load_universe(state).await?;
    let c = cfg.clone();
    let ranked = tokio::task::spawn_blocking(move || universe.rank(&c, Utc::now())).await.map_err(anyhow::Error::from)?;
    if ranked.is_empty() {
        return Err(ApiError::BadRequest("no tracked wallet meets these rules yet; add wallets or loosen the rules".into()));
    }
    cfg.leaders = ranked.into_iter().take(cfg.max_leaders).map(|(w, _)| LeaderPick { wallet: w, weight: 1.0 }).collect();
    sqlx::query("UPDATE agents SET copy_config = $2 WHERE id = $1").bind(id).bind(serde_json::to_value(&*cfg).map_err(anyhow::Error::from)?).execute(&state.db).await?;
    Ok(())
}

#[derive(Deserialize)]
pub struct PromoteBody {
    network: String,
    /// The wallet that created the vault on the target network.
    owner_wallet: Option<String>,
    /// Mainnet only: the owner understands this trades real money.
    #[serde(default)]
    confirm_real_money: bool,
}

/// Moves a stopped copy agent to another network: paper, or a chain where the
/// owner has created and funded a vault for it. The book restarts from that
/// network's balance; rules, backtests and the ledger carry over.
pub async fn promote(State(state): State<AppState>, AuthUser(user): AuthUser, Path(id): Path<Uuid>, Json(body): Json<PromoteBody>) -> ApiResult<Json<serde_json::Value>> {
    let (mut cfg, status, _) = copy_agent(&state, user, id).await?;
    if status == "running" {
        return Err(ApiError::Conflict("stop the agent before moving it".into()));
    }
    let agent = load_owned(&state, user, id).await?;
    let target = Network::parse(&body.network).ok_or_else(|| ApiError::BadRequest(format!("unknown network {}", body.network)))?;
    if target.as_str() == agent.network {
        return Err(ApiError::BadRequest(format!("the agent is already on {}", target.as_str())));
    }
    cfg.validate().map_err(ApiError::BadRequest)?;
    choose_leaders(&state, id, &mut cfg).await?;

    let (start_usd, owner, vault) = if target == Network::Paper {
        (cfg.starting_usd, None, None)
    } else {
        let net = state.nets.for_agent(target.as_str())?;
        if target.real_money() && !body.confirm_real_money {
            return Err(ApiError::BadRequest("mainnet trades real money: confirm to continue".into()));
        }
        let owner: Pubkey = body.owner_wallet.as_deref().or(agent.owner_wallet.as_deref())
            .and_then(|w| w.parse().ok()).ok_or_else(|| ApiError::BadRequest("connect the wallet that owns the vault".into()))?;
        let agent_key: Pubkey = agent.pubkey.parse().map_err(|e: solana_sdk::pubkey::ParsePubkeyError| ApiError::Internal(e.into()))?;
        let addr = net.chain.vault_pda(&owner, &agent_key);
        let v = net.chain.vault(&addr).await.map_err(ApiError::Internal)?
            .ok_or_else(|| ApiError::BadRequest(format!("create this agent's vault on {} first", target.as_str())))?;
        if v.agent != agent.pubkey || v.owner != owner.to_string() {
            return Err(ApiError::BadRequest("that vault belongs to a different agent or wallet".into()));
        }
        let usd = v.usdc_balance as f64 / 1e6;
        if usd < 0.01 {
            return Err(ApiError::BadRequest("the vault holds no USDC yet: deposit USDC, or SOL and convert it".into()));
        }
        (usd, Some(owner.to_string()), Some(addr.to_string()))
    };

    let key = agent_key(&state, id).await?;
    let sol = market::current_prices(&state.http, &[market::WSOL.to_string()]).await.get(market::WSOL).copied();
    let wallets: Vec<String> = cfg.leaders.iter().map(|l| l.wallet.clone()).collect();
    let book = Book::new(start_usd, &cfg.weights_for(&wallets));
    let rules = hex::encode(Sha256::digest(serde_json::to_vec(&cfg).map_err(anyhow::Error::from)?));
    let mut tx = state.db.begin().await?;
    sqlx::query("SELECT id FROM agents WHERE id = $1 FOR UPDATE").bind(id).execute(&mut *tx).await?;
    for table in ["paper_positions", "paper_lanes"] {
        sqlx::query(&format!("DELETE FROM {table} WHERE agent_id = $1")).bind(id).execute(&mut *tx).await?;
    }
    save_book(&mut tx, id, &Book { reserve: 0.0, fees: 0.0, ..book }).await?;
    sqlx::query(
        "UPDATE agents SET network = $2, owner_wallet = COALESCE($3, owner_wallet), vault_address = $4, book_start_usd = $5,
         paper_started_at = now(), paper_sol_start = $6 WHERE id = $1",
    )
    .bind(id).bind(target.as_str()).bind(&owner).bind(&vault).bind((target != Network::Paper).then_some(start_usd)).bind(sol)
    .execute(&mut *tx).await?;
    append(&mut tx, &id, &key, Entry {
        kind: "promote", usd: Some(start_usd), price_usd: sol, price_source: Some("jupiter:SOL"), network: Some(target.as_str()),
        note: Some(format!("from {} to {}{}; rules sha256 {rules}; leaders {}", agent.network, target.as_str(),
            vault.as_deref().map(|v| format!("; vault {v}")).unwrap_or_default(), wallets.join(","))),
        ..Default::default()
    }).await?;
    tx.commit().await?;
    snapshot(&state, id).await.ok();
    Ok(Json(serde_json::json!({ "ok": true, "network": target.as_str(), "starting_usd": start_usd, "vault": vault })))
}

pub async fn stop(State(state): State<AppState>, AuthUser(user): AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<serde_json::Value>> {
    let (_, status, _) = copy_agent(&state, user, id).await?;
    if status != "running" {
        return Ok(Json(serde_json::json!({ "ok": true })));
    }
    let key = agent_key(&state, id).await?;
    let mut tx = state.db.begin().await?;
    sqlx::query("UPDATE agents SET status = 'idle' WHERE id = $1").bind(id).execute(&mut *tx).await?;
    append(&mut tx, &id, &key, Entry { kind: "stop", ..Default::default() }).await?;
    tx.commit().await?;
    snapshot(&state, id).await.ok();
    Ok(Json(serde_json::json!({ "ok": true })))
}

/// Starts over: clears the book, ledger and equity history (only while stopped).
pub async fn reset(State(state): State<AppState>, AuthUser(user): AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<serde_json::Value>> {
    let (_, status, _) = copy_agent(&state, user, id).await?;
    if status == "running" {
        return Err(ApiError::Conflict("stop paper trading first".into()));
    }
    // On a chain the vault holds the money; wiping the book would lose track of it.
    let network: String = sqlx::query_scalar("SELECT network FROM agents WHERE id = $1").bind(id).fetch_one(&state.db).await?;
    if network != "paper" {
        return Err(ApiError::Conflict("only a paper record can be cleared; move the agent back to paper first".into()));
    }
    let mut tx = state.db.begin().await?;
    for table in ["paper_positions", "paper_lanes", "paper_ledger", "paper_equity"] {
        sqlx::query(&format!("DELETE FROM {table} WHERE agent_id = $1")).bind(id).execute(&mut *tx).await?;
    }
    sqlx::query("UPDATE agents SET paper_started_at = NULL, paper_reserve_usd = 0, paper_fees_usd = 0, paper_sol_start = NULL WHERE id = $1").bind(id).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

// ---------------------------------------------------------------- live signals

/// Called by the poller with a leader's new trades (oldest first).
pub async fn on_leader_trades(state: &AppState, leader: &str, trades: &[Trade]) {
    let agents: Vec<(Uuid, serde_json::Value, DateTime<Utc>)> = match sqlx::query_as(
        "SELECT id, copy_config, paper_started_at FROM agents WHERE kind = 'copy' AND status = 'running' AND paper_started_at IS NOT NULL
         AND copy_config->'leaders' @> jsonb_build_array(jsonb_build_object('wallet', $1::text))",
    ).bind(leader).fetch_all(&state.db).await {
        Ok(a) => a,
        Err(e) => { tracing::warn!("paper: {e:#}"); return; }
    };
    for (id, cfg, started) in agents {
        let Ok(cfg) = serde_json::from_value::<CopyConfig>(cfg) else { continue };
        for t in trades.iter().filter(|t| t.ts >= started) {
            if let Err(e) = handle(state, id, &cfg, leader, t).await {
                tracing::warn!(agent = %id, "paper signal failed: {e:#}");
            }
        }
        snapshot(state, id).await.ok();
    }
}

/// What a signal needs besides the book: the leader's position before this
/// trade, their typical size and record, and the live price we would fill at.
struct SignalFacts { held_before: f64, median: f64, stats: Option<(f64, Option<f64>)>, price: f64, source: &'static str }

async fn signal_facts(state: &AppState, cfg: &CopyConfig, leader: &str, t: &Trade) -> Result<SignalFacts> {
    let leader_trades = wallets::load_trades(state, leader).await?;
    let held_before: f64 = leader_trades.iter().filter(|x| x.mint == t.mint && (x.ts, &x.signature) < (t.ts, &t.signature))
        .fold(0.0, |h, x| match x.side { Side::Buy => h + x.token_amount, Side::Sell => (h - x.token_amount).max(0.0) });
    let median = median(leader_trades.iter().filter(|x| x.ts < t.ts).filter_map(|x| x.usd).collect());
    let stats: Option<(f64, Option<f64>)> = sqlx::query_as("SELECT pnl_usd, win_rate FROM wallet_stats WHERE wallet = $1 AND window_days = $2")
        .bind(leader).bind(cfg.window_days).fetch_optional(&state.db).await?;
    // Live price: Jupiter now (we act after the leader), else the leader's fill.
    let live = market::current_prices(&state.http, &[t.mint.clone()]).await.get(&t.mint).copied().filter(|p| p.is_finite() && *p > 0.0);
    let (price, source) = match (live, t.price_usd()) {
        (Some(p), _) => (p, "jupiter"),
        (None, Some(p)) => (p, "leader"),
        (None, None) => (0.0, "none"),
    };
    Ok(SignalFacts { held_before, median, stats, price, source })
}

fn decide(book: &Book, cfg: &CopyConfig, leader: &str, t: &Trade, f: &SignalFacts) -> (SignalView, Decision) {
    let signal = SignalView {
        leader: leader.to_string(),
        side: t.side,
        mint: t.mint.clone(),
        leader_usd: t.usd.unwrap_or(0.0),
        leader_price: t.price_usd().unwrap_or(0.0),
        leader_median_usd: f.median,
        leader_sell_fraction: if t.side == Side::Sell && f.held_before > 0.0 { (t.token_amount / f.held_before).min(1.0) } else { 1.0 },
        leader_weight: book.lanes.get(leader).map_or(0.0, |l| l.weight),
        leader_pnl_usd: f.stats.map_or(0.0, |s| s.0),
        leader_win_rate: f.stats.and_then(|s| s.1).unwrap_or(0.0),
        hour_utc: t.ts.hour(),
    };
    let strategy = cfg.build_strategy();
    let price = f.price;
    let mark = |m: &str| if m == t.mint { Some(price) } else { None };
    let mut decision = book.decide(cfg, strategy.as_ref(), &signal, &mark);
    if price <= 0.0 && !matches!(decision, Decision::Skip { .. }) {
        decision = Decision::Skip { reason: "no price available".into() };
    }
    (signal, decision)
}

async fn handle(state: &AppState, id: Uuid, cfg: &CopyConfig, leader: &str, t: &Trade) -> Result<()> {
    let key = agent_key(state, id).await?;
    let (network, vault): (String, Option<String>) = sqlx::query_as("SELECT network, vault_address FROM agents WHERE id = $1").bind(id).fetch_one(&state.db).await?;
    let facts = signal_facts(state, cfg, leader, t).await?;
    if network != "paper" {
        return handle_live(state, id, &key, cfg, leader, t, &facts, &network, vault.as_deref()).await;
    }

    let mut tx = state.db.begin().await?;
    sqlx::query("SELECT id FROM agents WHERE id = $1 FOR UPDATE").bind(id).execute(&mut *tx).await?;
    let mut book = load_book(&mut tx, id).await?;
    let (signal, decision) = decide(&book, cfg, leader, t, &facts);
    let common = Entry { leader: Some(leader), leader_signature: Some(&t.signature), mint: Some(&t.mint), ..Default::default() };
    match &decision {
        Decision::Skip { reason } => {
            append(&mut tx, &id, &key, Entry { kind: "skip", usd: t.usd, note: Some(format!("{} {}: {reason}", signal.side.as_str(), fmt_usd(t.usd))), ..common }).await?;
        }
        d => {
            if let Some(f) = book.apply(cfg, leader, &t.mint, d, facts.price) {
                let note = match f.realized { Some(r) => format!("realized {}", fmt_usd(Some(r))), None => format!("leader {} {}", f.side.as_str(), fmt_usd(t.usd)) };
                append(&mut tx, &id, &key, Entry {
                    kind: f.side.as_str(), token_amount: Some(f.token_amount), usd: Some(f.usd), fee_usd: Some(f.fee_usd),
                    price_usd: Some(f.price), price_source: Some(facts.source), note: Some(note), ..common
                }).await?;
                save_book(&mut tx, id, &book).await?;
            }
        }
    }
    tx.commit().await?;
    Ok(())
}

/// A chain network: decide on the book as on paper, swap in the vault without
/// holding a database connection, then record what actually moved.
#[allow(clippy::too_many_arguments)]
async fn handle_live(state: &AppState, id: Uuid, key: &Keypair, cfg: &CopyConfig, leader: &str, t: &Trade, facts: &SignalFacts, network: &str, vault: Option<&str>) -> Result<()> {
    let lock = live::agent_lock(id);
    let _held = lock.lock().await;
    let mut conn = state.db.acquire().await?;
    let book = load_book(&mut conn, id).await?;
    drop(conn);
    let (signal, decision) = decide(&book, cfg, leader, t, facts);
    let common = Entry { leader: Some(leader), leader_signature: Some(&t.signature), mint: Some(&t.mint), network: Some(network), ..Default::default() };
    let skip_note = |reason: &str| format!("{} {}: {reason}", signal.side.as_str(), fmt_usd(t.usd));

    let order = match &decision {
        Decision::Skip { reason } => Err(reason.clone()),
        Decision::Buy { usd } => Ok(live::Order { mint: &t.mint, side: Side::Buy, usd: *usd, tokens: 0.0, price: facts.price }),
        Decision::Sell { fraction } => {
            let held = book.lanes.get(leader).and_then(|l| l.positions.get(&t.mint)).map_or(0.0, |p| p.amount);
            Ok(live::Order { mint: &t.mint, side: Side::Sell, usd: 0.0, tokens: held * fraction.clamp(0.0, 1.0), price: facts.price })
        }
    };
    let outcome = match order {
        Err(reason) => Err(reason),
        Ok(order) => {
            let net = state.nets.for_agent(network).map_err(|e| anyhow::anyhow!("{e}"))?;
            let vault = vault.and_then(|v| v.parse().ok()).ok_or_else(|| anyhow::anyhow!("no vault linked on {network}"))?;
            match live::execute(state, net, key, &vault, cfg, order).await {
                Ok(live::Outcome::Filled(f)) => Ok(f),
                Ok(live::Outcome::Skipped(why)) => Err(format!("vault: {why}")),
                Err(e) => {
                    tracing::warn!(agent = %id, network, "live fill failed: {e:#}");
                    Err(format!("swap failed: {e:#}"))
                }
            }
        }
    };

    let mut tx = state.db.begin().await?;
    sqlx::query("SELECT id FROM agents WHERE id = $1 FOR UPDATE").bind(id).execute(&mut *tx).await?;
    match outcome {
        Err(reason) => {
            append(&mut tx, &id, key, Entry { kind: "skip", usd: t.usd, note: Some(skip_note(&reason)), ..common }).await?;
        }
        Ok(f) => {
            let mut book = load_book(&mut tx, id).await?;
            let fill = book.apply_actual(cfg, leader, &t.mint, f.side, f.tokens, f.usd, f.fee_usd);
            let note = match fill.as_ref().and_then(|x| x.realized) { Some(r) => format!("realized {}", fmt_usd(Some(r))), None => format!("leader {} {}", f.side.as_str(), fmt_usd(t.usd)) };
            append(&mut tx, &id, key, Entry {
                kind: f.side.as_str(), token_amount: Some(f.tokens), usd: Some(f.usd), fee_usd: Some(f.fee_usd),
                price_usd: Some(if f.tokens > 0.0 { f.usd / f.tokens } else { facts.price }), price_source: Some(f.source),
                note: Some(note), tx_signature: Some(&f.tx), ..common
            }).await?;
            save_book(&mut tx, id, &book).await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

fn fmt_usd(v: Option<f64>) -> String {
    v.map(|x| format!("${x:.2}")).unwrap_or_else(|| "$?".into())
}

/// Records equity (cash + positions at current prices) and the hold-SOL benchmark.
async fn snapshot(state: &AppState, id: Uuid) -> Result<()> {
    let mut conn = state.db.acquire().await?;
    let book = load_book(&mut conn, id).await?;
    let (cfg, sol_start, network, book_start): (Option<serde_json::Value>, Option<f64>, String, Option<f64>) =
        sqlx::query_as("SELECT copy_config, paper_sol_start, network, book_start_usd FROM agents WHERE id = $1").bind(id).fetch_one(&mut *conn).await?;
    let starting = book_start.unwrap_or_else(|| cfg.and_then(|c| serde_json::from_value::<CopyConfig>(c).ok()).map_or(0.0, |c| c.starting_usd));
    let mut mints: Vec<String> = book.lanes.values().flat_map(|l| l.positions.keys().cloned()).collect();
    mints.push(market::WSOL.into());
    drop(conn); // never hold a pool connection across a network call
    let prices = market::current_prices(&state.http, &mints).await;
    let equity = book.equity(&|m| prices.get(m).copied());
    let bench = match (sol_start, prices.get(market::WSOL)) { (Some(a), Some(b)) if a > 0.0 => starting * b / a, _ => starting };
    sqlx::query("INSERT INTO paper_equity (agent_id, ts, equity_usd, cash_usd, benchmark_usd, network) VALUES ($1, now(), $2, $3, $4, $5) ON CONFLICT DO NOTHING")
        .bind(id).bind(equity).bind(book.cash()).bind(bench).bind(network).execute(&state.db).await?;
    Ok(())
}

pub fn spawn_snapshots(state: AppState) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(300));
        loop {
            tick.tick().await;
            let running: Vec<(Uuid,)> = sqlx::query_as("SELECT id FROM agents WHERE kind = 'copy' AND status = 'running'").fetch_all(&state.db).await.unwrap_or_default();
            for (id,) in running { snapshot(&state, id).await.ok(); }
        }
    });
}

// ---------------------------------------------------------------- summary

#[derive(Serialize)]
pub struct PositionView {
    leader: String,
    mint: String,
    amount: f64,
    cost_usd: f64,
    value_usd: Option<f64>,
}

/// A running or stopped paper agent's value now and its starting balance.
pub async fn value(state: &AppState, id: Uuid) -> Result<Option<(f64, f64)>> {
    let mut conn = state.db.acquire().await?;
    let (cfg, book_start): (Option<serde_json::Value>, Option<f64>) = sqlx::query_as("SELECT copy_config, book_start_usd FROM agents WHERE id = $1").bind(id).fetch_one(&mut *conn).await?;
    let Some(cfg) = cfg.and_then(|c| serde_json::from_value::<CopyConfig>(c).ok()) else { return Ok(None) };
    let book = load_book(&mut conn, id).await?;
    if book.lanes.is_empty() {
        return Ok(None);
    }
    drop(conn);
    let mints: Vec<String> = book.lanes.values().flat_map(|l| l.positions.keys().cloned()).collect();
    let prices = market::current_prices(&state.http, &mints).await;
    Ok(Some((book.equity(&|m| prices.get(m).copied()), book_start.unwrap_or(cfg.starting_usd))))
}

pub async fn summary(State(state): State<AppState>, AuthUser(user): AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<serde_json::Value>> {
    let (cfg, status, started) = copy_agent(&state, user, id).await?;
    let mut conn = state.db.acquire().await?;
    let book = load_book(&mut conn, id).await?;
    let (network, book_start): (String, Option<f64>) = sqlx::query_as("SELECT network, book_start_usd FROM agents WHERE id = $1").bind(id).fetch_one(&mut *conn).await?;
    let starting = book_start.unwrap_or(cfg.starting_usd);
    drop(conn);
    let mints: Vec<String> = book.lanes.values().flat_map(|l| l.positions.keys().cloned()).collect();
    let prices = market::current_prices(&state.http, &mints).await;
    let mut conn = state.db.acquire().await?;
    let positions: Vec<PositionView> = book.lanes.iter().flat_map(|(leader, l)| l.positions.iter().map(|(m, p)| PositionView {
        leader: leader.clone(), mint: m.clone(), amount: p.amount, cost_usd: p.cost, value_usd: prices.get(m).map(|x| x * p.amount),
    })).collect();
    let equity = book.equity(&|m| prices.get(m).copied());
    let curve: Vec<(DateTime<Utc>, f64, f64)> = sqlx::query_as(
        "SELECT ts, equity_usd, benchmark_usd FROM paper_equity WHERE agent_id = $1 AND network = $2 ORDER BY ts",
    ).bind(id).bind(&network).fetch_all(&mut *conn).await?;
    let counts: Vec<(String, i64)> = sqlx::query_as("SELECT kind, count(*) FROM paper_ledger WHERE agent_id = $1 GROUP BY kind").bind(id).fetch_all(&mut *conn).await?;
    let realized: Option<f64> = sqlx::query_scalar("SELECT sum(substring(note from 'realized \\$(-?[0-9.]+)')::float8) FROM paper_ledger WHERE agent_id = $1 AND kind = 'sell'")
        .bind(id).fetch_one(&mut *conn).await?;
    // Thin the curve to at most ~400 points for the chart.
    let step = (curve.len() / 400).max(1);
    let curve: Vec<serde_json::Value> = curve.iter().enumerate().filter(|(i, _)| i % step == 0 || *i + 1 == curve.len())
        .map(|(_, (ts, e, b))| serde_json::json!({ "ts": ts, "equity": e, "benchmark": b })).collect();
    let bench_last = curve.last().and_then(|p| p["benchmark"].as_f64());
    Ok(Json(serde_json::json!({
        "status": status,
        "network": network,
        "started_at": started,
        "config": cfg,
        "starting_usd": starting,
        "equity_usd": equity,
        "cash_usd": book.cash(),
        "reserve_usd": book.reserve,
        "fees_usd": book.fees,
        "return_pct": if starting > 0.0 && started.is_some() { Some((equity / starting - 1.0) * 100.0) } else { None },
        "benchmark_return_pct": bench_last.filter(|_| started.is_some() && starting > 0.0).map(|b| (b / starting - 1.0) * 100.0),
        "realized_usd": realized.unwrap_or(0.0),
        "counts": counts.into_iter().collect::<HashMap<_, _>>(),
        "lanes": book.lanes.iter().map(|(l, lane)| serde_json::json!({ "leader": l, "weight": lane.weight, "budget_usd": lane.budget, "cash_usd": lane.cash })).collect::<Vec<_>>(),
        "positions": positions,
        "curve": curve,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_detects_edits_reorders_and_forged_signatures() {
        let key = Keypair::new();
        let agent = Uuid::new_v4();
        let mut rows = Vec::new();
        let mut prev = GENESIS.to_string();
        // A version 1 entry from before networks, then version 2 entries on paper and on devnet.
        for (seq, version, network, tx) in [(1, 1, "paper", None), (2, 2, "paper", None), (3, 2, "devnet", Some("5xTx"))] {
            let ts = DateTime::from_timestamp_millis(1_700_000_000_000 + seq * 1000).unwrap();
            let v1 = canonical(seq, &agent, ts, "buy", "L", "sig", "M", Some(1.0), Some(10.0), Some(0.03), Some(10.0), "jupiter", "", &prev);
            let body = if version == 1 { v1 } else { canonical_v2(&v1, network, tx.unwrap_or("")) };
            let hash = hex::encode(Sha256::digest(body.as_bytes()));
            rows.push(LedgerRow { seq, ts, kind: "buy".into(), leader: Some("L".into()), leader_signature: Some("sig".into()), mint: Some("M".into()),
                token_amount: Some(1.0), usd: Some(10.0), fee_usd: Some(0.03), price_usd: Some(10.0), price_source: Some("jupiter".into()), note: Some(String::new()),
                prev_hash: prev.clone(), hash: hash.clone(), agent_signature: key.sign_message(hash.as_bytes()).to_string(),
                network: network.into(), tx_signature: tx.map(String::from), version });
            prev = hash;
        }
        let pk = key.pubkey().to_string();
        assert!(verify_chain(&agent, &pk, &rows).0);
        let mut edited = rows.clone();
        edited[1].usd = Some(11.0);
        assert_eq!(verify_chain(&agent, &pk, &edited).1, Some(2));
        // Version 2 also covers where the trade happened and its transaction.
        let mut moved = rows.clone();
        moved[2].network = "mainnet".into();
        assert_eq!(verify_chain(&agent, &pk, &moved).1, Some(3));
        let mut retx = rows.clone();
        retx[2].tx_signature = Some("other".into());
        assert_eq!(verify_chain(&agent, &pk, &retx).1, Some(3));
        let mut downgraded = rows.clone();
        downgraded[2].version = 1;
        assert_eq!(verify_chain(&agent, &pk, &downgraded).1, Some(3));
        let mut dropped = rows.clone();
        dropped.remove(1);
        assert!(!verify_chain(&agent, &pk, &dropped).0);
        assert!(!verify_chain(&agent, &Keypair::new().pubkey().to_string(), &rows).0);
    }
}
