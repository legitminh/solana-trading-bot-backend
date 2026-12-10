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
mod portfolio;
mod discovery;
mod feed;
mod networks;
mod jupiter;
mod trades;
mod live;
#[cfg(test)]
mod live_e2e;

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
    /// One chain connection per enabled network (localnet, devnet, mainnet).
    pub nets: Arc<networks::Networks>,
    pub oauth: Arc<oauth::OAuthConfig>,
    pub http: reqwest::Client,
    pub history: Arc<market::HistorySource>,
    pub discovery: Arc<discovery::Settings>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,sqlx=warn".into()))
        .init();

    // A malformed .env would otherwise load only the lines before the bad one.
    if let Err(e) = dotenvy::dotenv() {
        if !e.not_found() {
            anyhow::bail!("could not read .env: {e} (quote values that contain spaces)");
        }
    }
    let cfg = config::Config::from_env()?;
    let db = PgPoolOptions::new().max_connections(10).connect(&cfg.database_url).await.context("connecting to Postgres")?;
    sqlx::migrate!("./migrations").run(&db).await.context("running migrations")?;
    let nets = networks::Networks::from_env(cfg.program_id)?;
    tracing::info!(networks = ?nets.iter().map(|n| n.network.as_str()).collect::<Vec<_>>(), default = ?nets.default.map(|n| n.as_str()), "chains");
    // Agents made before multi-network support ran on the single configured network.
    if let Some(n) = nets.default {
        sqlx::query("UPDATE agents SET network = $1 WHERE kind = 'dca' AND network = 'paper'").bind(n.as_str()).execute(&db).await?;
    }
    let oauth = oauth::OAuthConfig::from_env();
    tracing::info!(providers = ?oauth.providers.iter().map(|p| p.name()).collect::<Vec<_>>(), "oauth");
    let history = market::HistorySource::from_env();
    tracing::info!(source = history.name(), "wallet history");
    let http = reqwest::Client::builder().user_agent("tallyhand-agent-server/0.1").build()?;
    let state = AppState { db, cfg: Arc::new(cfg), nets: Arc::new(nets), oauth: Arc::new(oauth), http, history: Arc::new(history), discovery: Arc::new(discovery::Settings::from_env()) };
    feed::mark_start();

    for net in state.nets.iter() {
        bootstrap_chain(net, state.cfg.fallback_price).await;
    }
    scheduler::spawn(state.clone());
    wallets::spawn_workers(state.clone());
    paper::spawn_snapshots(state.clone());
    discovery::spawn(state.clone());
    // Test networks price mock swaps with the admin price; mainnet reads Pyth instead.
    for net in state.nets.iter().filter(|n| !n.network.real_money()) {
        scheduler::spawn_price_feed(net.clone());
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
        .route("/api/agents/{id}/trades", get(trades::trades))
        .route("/api/copy/defaults", get(paper::defaults))
        .route("/api/copy/check-script", post(paper::check_script))
        .route("/api/leaderboard", get(wallets::leaderboard))
        .route("/api/portfolio", get(portfolio::summary))
        .route("/api/feed", get(feed::public_feed))
        .route("/api/admin/trades", get(feed::admin_trades))
        .route("/api/admin/stats", get(feed::admin_stats))
        .route("/api/admin/discovery/run", post(feed::admin_run_discovery))
        .route("/api/admin/wallets/{address}/track", post(feed::admin_track))
        .route("/api/portfolio/history", get(portfolio::history))
        .route("/api/wallets", post(wallets::add))
        .route("/api/wallets/{address}", get(wallets::detail))
        .route("/api/wallets/{address}/sync", post(wallets::resync))
        .route("/api/agents/{id}/copy", put(paper::save_config))
        .route("/api/agents/{id}/backtest", post(paper::run_backtest).get(paper::latest_backtest))
        .route("/api/agents/{id}/paper", get(paper::summary))
        .route("/api/agents/{id}/paper/start", post(paper::start))
        .route("/api/agents/{id}/paper/stop", post(paper::stop))
        .route("/api/agents/{id}/paper/reset", post(paper::reset))
        .route("/api/agents/{id}/promote", post(paper::promote))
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

/// Funds the platform key on test networks and creates the program config if needed.
async fn bootstrap_chain(net: &networks::Net, fallback_price: u64) {
    let platform = net.platform.pubkey();
    let network = net.network.as_str();
    tracing::info!(network, %platform, program = %net.chain.program_id, "chain");
    if net.network.real_money() {
        // Mainnet's config is always a live (Jupiter) config around real USDC, never a mock.
        let price = scheduler::fetch_sol_price(&reqwest::Client::new()).await.unwrap_or(fallback_price);
        match net.chain.ensure_live_config(&net.platform, price).await {
            Ok(cfg) => tracing::info!(network, usdc_mint = %cfg.usdc_mint, paused = cfg.paused, "live program config ready"),
            Err(e) => tracing::warn!(network, "live program config not ready (is the program deployed and the platform key funded?): {e:#}"),
        }
        return;
    }
    match net.chain.rpc.get_balance(&platform).await {
        Ok(balance) if balance < 1_000_000_000 => {
            match net.chain.rpc.request_airdrop(&platform, 2_000_000_000).await {
                Ok(_) => tracing::info!(network, "requested a 2 SOL airdrop for the platform key"),
                Err(e) => tracing::warn!(network, "airdrop failed ({e}); fund {platform} at https://faucet.solana.com"),
            }
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        }
        Ok(_) => {}
        Err(e) => tracing::warn!(network, "RPC unreachable at {}: {e}", net.rpc_url),
    }
    let price = scheduler::fetch_sol_price(&reqwest::Client::new()).await.unwrap_or(fallback_price);
    match net.chain.ensure_config(&net.platform, price).await {
        Ok(cfg) => tracing::info!(network, usdc_mint = %cfg.usdc_mint, admin = %cfg.admin, "program config ready"),
        Err(e) => tracing::warn!(network, "program config not ready (is the program deployed?): {e:#}"),
    }
}

/// One network as the app sees it: where to send transactions and what the vault program offers there.
async fn network_view(net: &networks::Net) -> serde_json::Value {
    let cfg = net.chain.program_config().await.ok().flatten();
    serde_json::json!({
        "network": net.network.as_str(),
        "cluster": net.network.cluster(),
        "real_money": net.network.real_money(),
        "rpc_url": net.public_rpc_url,
        "program_id": net.chain.program_id.to_string(),
        "usdc_mint": cfg.as_ref().map(|c| c.usdc_mint.to_string()),
        "price_usdc_per_sol": cfg.as_ref().map(|c| c.price_usdc_per_sol),
        "mock_swap": cfg.as_ref().map(|c| c.mock),
    })
}

async fn public_config(State(state): State<AppState>) -> Json<serde_json::Value> {
    let mut networks = vec![serde_json::json!({ "network": "paper", "cluster": "paper", "real_money": false })];
    for net in state.nets.iter() {
        networks.push(network_view(net).await);
    }
    // The default network's fields at the top level, for clients that predate `networks`.
    let default = match state.nets.default.and_then(|n| state.nets.get(n)) {
        Some(net) => network_view(net).await,
        None => serde_json::json!({}),
    };
    let mut out = serde_json::json!({
        "networks": networks,
        "default_network": state.nets.default.map(|n| n.as_str()),
        "max_agents": state.cfg.max_agents_per_user,
        "default_rule": wallets::default_rule(),
        "oauth_providers": state.oauth.providers.iter().map(|p| p.name()).collect::<Vec<_>>(),
        "min_interval_secs": 10,
        "max_usdc_per_trade": 1_000_000,
    });
    if let (Some(o), Some(d)) = (out.as_object_mut(), default.as_object()) {
        for k in ["cluster", "rpc_url", "program_id", "usdc_mint", "price_usdc_per_sol", "mock_swap"] {
            if let Some(v) = d.get(k) { o.insert(k.into(), v.clone()); }
        }
    }
    Json(out)
}

