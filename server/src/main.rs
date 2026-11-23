mod agents;
mod auth;
mod chain;
mod config;
mod crypto;
mod error;
mod oauth;
mod scheduler;
mod market;
mod analytics;
mod strategy;
mod copytrade;
mod backtest;
mod wallets;
mod paper;

use anyhow::Context;
use axum::extract::State;
use axum::http::{header, HeaderValue, Method};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use solana_sdk::signature::Signer;
use sqlx::postgres::PgPoolOptions;
use std::sync::Arc;
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;

#[derive(Clone)]
pub struct AppState {
    pub db: sqlx::PgPool,
    pub cfg: Arc<config::Config>,
    pub chain: Arc<chain::Chain>,
    pub oauth: Arc<oauth::OAuthConfig>,
    pub http: reqwest::Client,
    pub history: Arc<market::HistorySource>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,sqlx=warn".into()))
        .init();

    let _ = dotenvy::dotenv();
    let cfg = config::Config::from_env()?;
    let db = PgPoolOptions::new().max_connections(10).connect(&cfg.database_url).await.context("connecting to Postgres")?;
    sqlx::migrate!("./migrations").run(&db).await.context("running migrations")?;
    let chain = chain::Chain::new(&cfg.rpc_url, cfg.program_id);
    let oauth = oauth::OAuthConfig::from_env();
    tracing::info!(providers = ?oauth.providers.iter().map(|p| p.name()).collect::<Vec<_>>(), "oauth");
    let history = market::HistorySource::from_env();
    tracing::info!(source = history.name(), "wallet history");
    let http = reqwest::Client::builder().user_agent("tallyhand-agent-server/0.1").build()?;
    let state = AppState { db, cfg: Arc::new(cfg), chain: Arc::new(chain), oauth: Arc::new(oauth), http, history: Arc::new(history) };

    bootstrap_chain(&state).await;
    scheduler::spawn(state.clone());
    wallets::spawn_workers(state.clone());
    paper::spawn_snapshots(state.clone());
    if state.cfg.cluster != "mainnet-beta" {
        scheduler::spawn_price_feed(state.clone());
    }

    let cors = CorsLayer::new()
        .allow_origin(state.cfg.cors_origins.iter().filter_map(|o| o.parse::<HeaderValue>().ok()).collect::<Vec<_>>())
        .allow_methods([Method::GET, Method::POST, Method::PUT, Method::PATCH, Method::DELETE])
        .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE]);

    let app = Router::new()
        .route("/api/health", get(|| async { "ok" }))
        .route("/api/config", get(public_config))
        .route("/api/auth/signup", post(auth::signup))
        .route("/api/auth/login", post(auth::login))
        .route("/api/auth/logout", post(auth::logout))
        .route("/api/auth/{provider}/start", get(oauth::start))
        .route("/api/auth/{provider}/callback", get(oauth::callback))
        .route("/api/me", get(auth::me))
        .route("/api/agents", get(agents::list).post(agents::create))
        .route("/api/agents/{id}", get(agents::get).patch(agents::rename).delete(agents::delete))
        .route("/api/agents/{id}/sync", post(agents::sync))
        .route("/api/agents/{id}/events", get(agents::events))
        .route("/api/copy/defaults", get(paper::defaults))
        .route("/api/copy/check-script", post(paper::check_script))
        .route("/api/leaderboard", get(wallets::leaderboard))
        .route("/api/wallets", post(wallets::add))
        .route("/api/wallets/{address}", get(wallets::detail))
        .route("/api/wallets/{address}/sync", post(wallets::resync))
        .route("/api/agents/{id}/copy", put(paper::save_config))
        .route("/api/agents/{id}/backtest", post(paper::run_backtest).get(paper::latest_backtest))
        .route("/api/agents/{id}/paper", get(paper::summary))
        .route("/api/agents/{id}/paper/start", post(paper::start))
        .route("/api/agents/{id}/paper/stop", post(paper::stop))
        .route("/api/agents/{id}/paper/reset", post(paper::reset))
        .route("/api/agents/{id}/ledger", get(paper::ledger))
        .route("/api/agents/{id}/ledger/verify", get(paper::verify))
        .route("/api/agents/{id}/ledger/export", get(paper::export))
        .layer(cors)
        .layer(TraceLayer::new_for_http())
        .with_state(state.clone());

    let listener = tokio::net::TcpListener::bind(&state.cfg.bind_addr).await?;
    tracing::info!("listening on {}", state.cfg.bind_addr);
    axum::serve(listener, app).await?;
    Ok(())
}

/// Funds the platform key on test clusters and creates the program config if needed.
async fn bootstrap_chain(state: &AppState) {
    let platform = state.cfg.platform.pubkey();
    tracing::info!(%platform, program = %state.cfg.program_id, cluster = %state.cfg.cluster, "chain");
    if state.cfg.cluster != "mainnet-beta" {
        match state.chain.rpc.get_balance(&platform).await {
            Ok(balance) if balance < 1_000_000_000 => {
                match state.chain.rpc.request_airdrop(&platform, 2_000_000_000).await {
                    Ok(_) => tracing::info!("requested a 2 SOL airdrop for the platform key"),
                    Err(e) => tracing::warn!("airdrop failed ({e}); fund {platform} at https://faucet.solana.com"),
                }
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("RPC unreachable at {}: {e}", state.cfg.rpc_url),
        }
    }
    let price = scheduler::fetch_sol_price(&reqwest::Client::new()).await.unwrap_or(state.cfg.fallback_price);
    match state.chain.ensure_config(&state.cfg.platform, price).await {
        Ok(cfg) => tracing::info!(usdc_mint = %cfg.usdc_mint, admin = %cfg.admin, "program config ready"),
        Err(e) => tracing::warn!("program config not ready (is the program deployed?): {e:#}"),
    }
}

async fn public_config(State(state): State<AppState>) -> Json<serde_json::Value> {
    let cfg = state.chain.program_config().await.ok().flatten();
    Json(serde_json::json!({
        "cluster": state.cfg.cluster,
        "rpc_url": std::env::var("PUBLIC_SOLANA_RPC_URL").unwrap_or_else(|_| state.cfg.rpc_url.clone()),
        "program_id": state.cfg.program_id.to_string(),
        "usdc_mint": cfg.as_ref().map(|c| c.usdc_mint.to_string()),
        "price_usdc_per_sol": cfg.as_ref().map(|c| c.price_usdc_per_sol),
        "mock_swap": cfg.as_ref().map(|c| c.mock),
        "max_agents": state.cfg.max_agents_per_user,
        "oauth_providers": state.oauth.providers.iter().map(|p| p.name()).collect::<Vec<_>>(),
        "min_interval_secs": 10,
        "max_usdc_per_trade": 1_000_000,
    }))
}
