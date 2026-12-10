use crate::auth::AuthUser;
use crate::chain::VaultState;
use crate::crypto::{event_message, new_agent_key, open_agent_key};
use crate::error::{ApiError, ApiResult};
use crate::networks::Network;
use crate::AppState;
use axum::extract::{Path, State};
use axum::Json;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use solana_sdk::pubkey::Pubkey;
use solana_sdk::signature::Signature;
use std::str::FromStr;
use uuid::Uuid;

#[derive(Serialize, sqlx::FromRow)]
pub struct AgentRow {
    pub id: Uuid,
    pub name: String,
    pub pubkey: String,
    pub status: String,
    pub interval_secs: i64,
    pub max_usdc_per_trade: i64,
    pub owner_wallet: Option<String>,
    pub vault_address: Option<String>,
    pub next_run_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    /// "dca" (vault, on-chain buys) or "copy" (copy trading, paper for now).
    pub kind: String,
    pub copy_config: Option<serde_json::Value>,
    pub paper_started_at: Option<DateTime<Utc>>,
    /// "paper", "localnet", "devnet" or "mainnet".
    pub network: String,
}

#[derive(Serialize)]
pub struct AgentView {
    #[serde(flatten)]
    agent: AgentRow,
    vault: Option<VaultState>,
    /// Set when the vault could not be read from the chain.
    vault_error: Option<String>,
}

const AGENT_COLUMNS: &str =
    "id, name, pubkey, status, interval_secs, max_usdc_per_trade, owner_wallet, vault_address, next_run_at, created_at, kind, copy_config, paper_started_at, network";

pub async fn load_owned(state: &AppState, user: Uuid, id: Uuid) -> ApiResult<AgentRow> {
    sqlx::query_as(&format!("SELECT {AGENT_COLUMNS} FROM agents WHERE id = $1 AND user_id = $2"))
        .bind(id)
        .bind(user)
        .fetch_optional(&state.db)
        .await?
        .ok_or(ApiError::NotFound)
}

async fn view(state: &AppState, agent: AgentRow) -> AgentView {
    let (vault, vault_error) = match (agent.vault_address.as_deref().map(Pubkey::from_str), state.nets.for_agent(&agent.network)) {
        (Some(Ok(addr)), Ok(net)) => match net.chain.vault(&addr).await {
            Ok(v) => (v, None),
            Err(e) => (None, Some(format!("{e:#}"))),
        },
        (Some(Ok(_)), Err(e)) => (None, Some(e.to_string())),
        _ => (None, None),
    };
    AgentView { agent, vault, vault_error }
}

pub async fn list(State(state): State<AppState>, AuthUser(user): AuthUser) -> ApiResult<Json<Vec<AgentView>>> {
    let rows: Vec<AgentRow> =
        sqlx::query_as(&format!("SELECT {AGENT_COLUMNS} FROM agents WHERE user_id = $1 ORDER BY created_at"))
            .bind(user)
            .fetch_all(&state.db)
            .await?;
    let views = futures_join(rows.into_iter().map(|row| view(&state, row))).await;
    Ok(Json(views))
}

async fn futures_join<F: std::future::Future<Output = AgentView>>(futs: impl Iterator<Item = F>) -> Vec<AgentView> {
    let mut out = Vec::new();
    for f in futs {
        out.push(f.await);
    }
    out
}

pub async fn get(State(state): State<AppState>, AuthUser(user): AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<AgentView>> {
    let agent = load_owned(&state, user, id).await?;
    Ok(Json(view(&state, agent).await))
}

#[derive(Deserialize)]
pub struct CreateAgent {
    name: String,
    #[serde(default)]
    kind: Option<String>,
    /// Vault agents only: the chain network the vault lives on. Defaults to the server's default network.
    #[serde(default)]
    network: Option<String>,
}

pub async fn create(State(state): State<AppState>, AuthUser(user): AuthUser, Json(body): Json<CreateAgent>) -> ApiResult<Json<AgentView>> {
    let name = body.name.trim();
    if name.is_empty() || name.chars().count() > 40 {
        return Err(ApiError::BadRequest("name the agent in 1 to 40 characters".into()));
    }
    let kind = body.kind.as_deref().unwrap_or("dca");
    if !["dca", "copy"].contains(&kind) {
        return Err(ApiError::BadRequest("kind is dca or copy".into()));
    }
    // Copy agents start on paper and are promoted later; vault agents live on a chain.
    let network = if kind == "copy" {
        Network::Paper
    } else {
        let n = match body.network.as_deref() {
            Some(s) => Network::parse(s).ok_or_else(|| ApiError::BadRequest(format!("unknown network {s}")))?,
            None => state.nets.default.ok_or_else(|| ApiError::BadRequest("no chain network is enabled on this server".into()))?,
        };
        // Mainnet is only listed when MAINNET_ENABLED is set (see networks.rs).
        state.nets.for_agent(n.as_str())?;
        n
    };
    let key = new_agent_key(&state.cfg.agent_master_key)?;

    let mut tx = state.db.begin().await?;
    // Lock the user row so two concurrent creates cannot both pass the limit check.
    sqlx::query("SELECT id FROM users WHERE id = $1 FOR UPDATE").bind(user).execute(&mut *tx).await?;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM agents WHERE user_id = $1").bind(user).fetch_one(&mut *tx).await?;
    if count >= state.cfg.max_agents_per_user {
        return Err(ApiError::Conflict(format!("you can have up to {} agents; delete one first", state.cfg.max_agents_per_user)));
    }
    let agent: AgentRow = sqlx::query_as(&format!(
        "INSERT INTO agents (id, user_id, name, pubkey, secret_enc, secret_nonce, kind, copy_config, network) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) RETURNING {AGENT_COLUMNS}"
    ))
    .bind(Uuid::new_v4())
    .bind(user)
    .bind(name)
    .bind(&key.pubkey)
    .bind(&key.ciphertext)
    .bind(&key.nonce)
    .bind(kind)
    .bind((kind == "copy").then(|| serde_json::to_value(crate::copytrade::CopyConfig::default()).unwrap()))
    .bind(network.as_str())
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Json(AgentView { agent, vault: None, vault_error: None }))
}

#[derive(Deserialize)]
pub struct Rename {
    name: String,
}

pub async fn rename(State(state): State<AppState>, AuthUser(user): AuthUser, Path(id): Path<Uuid>, Json(body): Json<Rename>) -> ApiResult<Json<AgentView>> {
    let name = body.name.trim();
    if name.is_empty() || name.chars().count() > 40 {
        return Err(ApiError::BadRequest("name the agent in 1 to 40 characters".into()));
    }
    let agent: AgentRow = sqlx::query_as(&format!("UPDATE agents SET name = $3 WHERE id = $1 AND user_id = $2 RETURNING {AGENT_COLUMNS}"))
        .bind(id)
        .bind(user)
        .bind(name)
        .fetch_optional(&state.db)
        .await?
        .ok_or(ApiError::NotFound)?;
    Ok(Json(view(&state, agent).await))
}

pub async fn delete(State(state): State<AppState>, AuthUser(user): AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<serde_json::Value>> {
    let agent = load_owned(&state, user, id).await?;
    if let Some(addr) = agent.vault_address.as_deref().and_then(|a| Pubkey::from_str(a).ok()) {
        let net = state.nets.for_agent(&agent.network)?;
        if net.chain.vault(&addr).await.map_err(ApiError::Internal)?.is_some() {
            return Err(ApiError::Conflict("close this agent's vault first so its funds return to your wallet".into()));
        }
    }
    sqlx::query("DELETE FROM agents WHERE id = $1 AND user_id = $2").bind(id).bind(user).execute(&state.db).await?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

#[derive(Deserialize)]
pub struct SyncBody {
    /// Set when linking a vault for the first time (or relinking from another wallet).
    owner_wallet: Option<String>,
}

/// Re-reads the agent's vault from the chain and mirrors it: linked wallet,
/// interval, cap, and running state (vault.active).
pub async fn sync(State(state): State<AppState>, AuthUser(user): AuthUser, Path(id): Path<Uuid>, Json(body): Json<SyncBody>) -> ApiResult<Json<AgentView>> {
    let agent = load_owned(&state, user, id).await?;
    if agent.kind != "dca" {
        return Err(ApiError::BadRequest("copy agents have no vault yet".into()));
    }
    let net = state.nets.for_agent(&agent.network)?;
    let agent_key = Pubkey::from_str(&agent.pubkey).map_err(|e| ApiError::Internal(e.into()))?;
    let owner = match body.owner_wallet.as_deref().or(agent.owner_wallet.as_deref()) {
        Some(w) => Pubkey::from_str(w).map_err(|_| ApiError::BadRequest("wallet address is not valid".into()))?,
        None => return Err(ApiError::BadRequest("connect a wallet and create a vault first".into())),
    };
    let address = net.chain.vault_pda(&owner, &agent_key);
    let vault = net.chain.vault(&address).await.map_err(ApiError::Internal)?;

    // The vault was closed: what is left of the agent's gas goes back to its owner too.
    if vault.is_none() && agent.vault_address.is_some() {
        let keys: (Vec<u8>, Vec<u8>) = sqlx::query_as("SELECT secret_enc, secret_nonce FROM agents WHERE id = $1").bind(id).fetch_one(&state.db).await?;
        match open_agent_key(&state.cfg.agent_master_key, &keys.0, &keys.1) {
            Ok(key) => if let Err(e) = net.chain.sweep_gas(&key, &owner).await { tracing::warn!(agent = %id, "returning gas: {e:#}"); },
            Err(e) => tracing::warn!(agent = %id, "agent key: {e:#}"),
        }
    }
    let updated: AgentRow = match &vault {
        None => sqlx::query_as(&format!(
            "UPDATE agents SET owner_wallet = NULL, vault_address = NULL, status = 'idle', next_run_at = NULL
             WHERE id = $1 RETURNING {AGENT_COLUMNS}"
        ))
        .bind(id)
        .fetch_one(&state.db)
        .await?,
        Some(v) => {
            if v.agent != agent.pubkey || v.owner != owner.to_string() {
                return Err(ApiError::BadRequest("that vault belongs to a different agent or wallet".into()));
            }
            let status = if v.active { "running" } else { "idle" };
            // First run is due immediately unless the chain says the interval has not elapsed.
            let next = if v.active {
                let due = if v.last_trade_ts == 0 { 0 } else { v.last_trade_ts + v.interval_secs as i64 };
                Some(DateTime::<Utc>::from_timestamp(due.max(Utc::now().timestamp()), 0).unwrap_or_else(Utc::now))
            } else {
                None
            };
            sqlx::query_as(&format!(
                "UPDATE agents SET owner_wallet = $2, vault_address = $3, interval_secs = $4, max_usdc_per_trade = $5,
                 status = $6, next_run_at = $7 WHERE id = $1 RETURNING {AGENT_COLUMNS}"
            ))
            .bind(id)
            .bind(owner.to_string())
            .bind(address.to_string())
            .bind(v.interval_secs as i64)
            .bind(v.max_usdc_per_trade as i64)
            .bind(status)
            .bind(next)
            .fetch_one(&state.db)
            .await?
        }
    };
    Ok(Json(AgentView { agent: updated, vault, vault_error: None }))
}

#[derive(Serialize, sqlx::FromRow)]
pub struct EventRow {
    id: i64,
    kind: String,
    message: String,
    tx_signature: Option<String>,
    lamports: Option<i64>,
    usdc: Option<i64>,
    agent_signature: String,
    created_at: DateTime<Utc>,
    #[sqlx(skip)]
    verified: bool,
}

pub async fn events(State(state): State<AppState>, AuthUser(user): AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<Vec<EventRow>>> {
    let agent = load_owned(&state, user, id).await?;
    let mut rows: Vec<EventRow> = sqlx::query_as(
        "SELECT id, kind, message, tx_signature, lamports, usdc, agent_signature, created_at
         FROM agent_events WHERE agent_id = $1 ORDER BY id DESC LIMIT 50",
    )
    .bind(id)
    .fetch_all(&state.db)
    .await?;
    let pubkey = Pubkey::from_str(&agent.pubkey).map_err(|e| ApiError::Internal(e.into()))?;
    for row in &mut rows {
        let msg = event_message(&id, &row.kind, &row.message, row.tx_signature.as_deref(), row.created_at.timestamp());
        row.verified = Signature::from_str(&row.agent_signature).is_ok_and(|sig| sig.verify(pubkey.as_ref(), msg.as_bytes()));
    }
    Ok(Json(rows))
}
