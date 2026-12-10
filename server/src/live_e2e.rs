//! End to end on a test network: a copy agent is created, its owner funds a
//! vault, the agent is promoted from paper and started, and a leader's buy and
//! sell of a real mainnet token flow through the same signal path the poller
//! uses. Opt-in, against a validator with the vault program and the local
//! Postgres (it makes and then deletes its own user):
//!
//!   VAULT_TEST_RPC=http://127.0.0.1:8899 cargo test live_copy -- --ignored

use crate::agents::{create, AgentRow};
use crate::auth::AuthUser;
use crate::chain::{ata_program, discriminator, token_program, Chain, SYSTEM_PROGRAM};
use crate::market::{Quote, Side, Trade};
use crate::{discovery, market, networks, oauth, paper, AppState};
use axum::extract::{Path, State};
use axum::Json;
use chrono::Utc;
use solana_sdk::instruction::{AccountMeta, Instruction};
use solana_sdk::pubkey::Pubkey;
use solana_sdk::signature::{Keypair, Signer};
use std::sync::Arc;
use uuid::Uuid;

const BONK: &str = "DezXAZ8z7PnrnRJjz3wXBoRgixCa6xjnB7YaB1pPB263";

async fn state() -> AppState {
    dotenvy::from_path("../.env").ok();
    let rpc = std::env::var("VAULT_TEST_RPC").expect("set VAULT_TEST_RPC");
    for k in ["DEVNET_RPC_URL", "MAINNET_RPC_URL", "SOLANA_RPC_URL"] {
        std::env::remove_var(k);
    }
    std::env::set_var("SOLANA_CLUSTER", "localnet");
    std::env::set_var("LOCALNET_RPC_URL", rpc);
    std::env::set_var("PLATFORM_KEYPAIR", "../onchain/keys/platform.json");
    let cfg = crate::config::Config::from_env().unwrap();
    let db = sqlx::postgres::PgPoolOptions::new().connect(&cfg.database_url).await.unwrap();
    sqlx::migrate!("./migrations").run(&db).await.unwrap();
    let nets = networks::Networks::from_env(cfg.program_id).unwrap();
    AppState {
        db,
        cfg: Arc::new(cfg),
        nets: Arc::new(nets),
        oauth: Arc::new(oauth::OAuthConfig::from_env()),
        http: reqwest::Client::new(),
        history: Arc::new(market::HistorySource::from_env()),
        discovery: Arc::new(discovery::Settings::from_env()),
    }
}

fn leader_trade(side: Side, usd: f64, tokens: f64) -> Trade {
    Trade { signature: format!("e2e-{}", Uuid::new_v4()), ts: Utc::now(), side, mint: BONK.into(), token_amount: tokens, quote: Quote::USD, quote_amount: usd, usd: Some(usd) }
}

#[tokio::test]
#[ignore]
async fn live_copy_agent_promoted_from_paper_trades_in_its_vault() {
    let state = state().await;
    let net = state.nets.get(networks::Network::Localnet).unwrap().clone();
    // A fresh validator: fund the platform key as the server does at startup.
    let sig = net.chain.rpc.request_airdrop(&net.platform.pubkey(), 5_000_000_000).await.unwrap();
    while !net.chain.rpc.confirm_transaction(&sig).await.unwrap() { tokio::time::sleep(std::time::Duration::from_millis(200)).await; }
    let price = crate::scheduler::fetch_sol_price(&state.http).await.unwrap_or(150_000_000);
    let program = net.chain.ensure_config(&net.platform, price).await.unwrap();
    assert!(program.mock, "run against a test network");

    // A throwaway user with a copy agent that follows one leader.
    let user = Uuid::new_v4();
    sqlx::query("INSERT INTO users (id, email, password_hash) VALUES ($1, $2, 'x')").bind(user).bind(format!("e2e-{user}@test.invalid")).execute(&state.db).await.unwrap();
    let result = run(&state, &net, user, &program.usdc_mint).await;
    sqlx::query("DELETE FROM users WHERE id = $1").bind(user).execute(&state.db).await.unwrap();
    result.unwrap();
}

async fn run(state: &AppState, net: &networks::Net, user: Uuid, usdc_mint: &Pubkey) -> anyhow::Result<()> {
    let body = serde_json::from_value(serde_json::json!({ "name": "e2e", "kind": "copy" }))?;
    let _ = create(State(state.clone()), AuthUser(user), Json(body)).await.map_err(|e| anyhow::anyhow!("{e}"))?;
    let agent: AgentRow = sqlx::query_as("SELECT id, name, pubkey, status, interval_secs, max_usdc_per_trade, owner_wallet, vault_address, next_run_at, created_at, kind, copy_config, paper_started_at, network FROM agents WHERE user_id = $1")
        .bind(user).fetch_one(&state.db).await?;
    assert_eq!(agent.network, "paper");
    let leader = Keypair::new().pubkey().to_string();
    let mut cfg = crate::copytrade::CopyConfig::default();
    cfg.leaders = vec![crate::copytrade::LeaderPick { wallet: leader.clone(), weight: 1.0 }];
    cfg.max_leaders = 1;
    cfg.min_leader_trade_usd = 0.0;
    let _ = paper::save_config(State(state.clone()), AuthUser(user), Path(agent.id), Json(cfg)).await.map_err(|e| anyhow::anyhow!("{e}"))?;

    // The owner (Phantom in the app) creates the vault, buys test USDC with SOL, and turns it on.
    let owner = Keypair::new();
    let sig = net.chain.rpc.request_airdrop(&owner.pubkey(), 2_000_000_000).await?;
    while !net.chain.rpc.confirm_transaction(&sig).await? { tokio::time::sleep(std::time::Duration::from_millis(200)).await; }
    let agent_key: Pubkey = agent.pubkey.parse()?;
    let vault = net.chain.vault_pda(&owner.pubkey(), &agent_key);
    let vault_usdc = Chain::ata(&vault, usdc_mint);
    let ix = |name: &str, args: Vec<u8>, accounts: Vec<AccountMeta>| {
        let mut data = discriminator("global", name).to_vec();
        data.extend(args);
        Instruction { program_id: net.chain.program_id, accounts, data }
    };
    let limits = [10u64.to_le_bytes(), 1_000_000u64.to_le_bytes()].concat();
    let o = owner.pubkey();
    net.chain.send(&[
        ix("create_vault", limits.clone(), vec![
            AccountMeta::new(o, true), AccountMeta::new_readonly(agent_key, false), AccountMeta::new_readonly(net.chain.config_pda(), false),
            AccountMeta::new_readonly(*usdc_mint, false), AccountMeta::new(vault, false), AccountMeta::new(vault_usdc, false),
            AccountMeta::new_readonly(token_program(), false), AccountMeta::new_readonly(ata_program(), false), AccountMeta::new_readonly(SYSTEM_PROGRAM, false),
        ]),
        ix("buy_test_usdc", 100_000_000u64.to_le_bytes().to_vec(), vec![
            AccountMeta::new(o, true), AccountMeta::new_readonly(vault, false), AccountMeta::new(net.chain.config_pda(), false),
            AccountMeta::new(*usdc_mint, false), AccountMeta::new(vault_usdc, false),
            AccountMeta::new_readonly(token_program(), false), AccountMeta::new_readonly(SYSTEM_PROGRAM, false),
        ]),
        // Gas, as the app's setup adds it: SOL in the vault for refills, and a little to the agent to start.
        ix("deposit", 50_000_000u64.to_le_bytes().to_vec(), vec![AccountMeta::new(o, true), AccountMeta::new(vault, false), AccountMeta::new_readonly(SYSTEM_PROGRAM, false)]),
        solana_sdk::system_instruction::transfer(&o, &agent_key, 3_000_000),
        ix("configure", [limits, vec![1]].concat(), vec![AccountMeta::new(o, true), AccountMeta::new(vault, false)]),
    ], &owner, &[]).await?;
    let cash = net.chain.token_balance(&vault_usdc).await?;
    assert!(cash > 1_000_000, "0.1 SOL of test USDC: {cash}");

    // Promote from paper, then start.
    let body = serde_json::from_value(serde_json::json!({ "network": "localnet", "owner_wallet": o.to_string() }))?;
    let promoted = paper::promote(State(state.clone()), AuthUser(user), Path(agent.id), Json(body)).await.map_err(|e| anyhow::anyhow!("{e}"))?;
    assert_eq!(promoted.0["starting_usd"].as_f64(), Some(cash as f64 / 1e6));
    let _ = paper::start(State(state.clone()), AuthUser(user), Path(agent.id)).await.map_err(|e| anyhow::anyhow!("{e}"))?;

    // The leader buys: the agent buys up to the vault's 1 USDC cap of BONK's mirror token.
    paper::on_leader_trades(state, &leader, &[leader_trade(Side::Buy, 500.0, 20_000_000.0)]).await;
    let mirror = Chain::ata(&vault, &net.chain.mirror_mint(&BONK.parse()?));
    let held = net.chain.token_balance(&mirror).await?;
    let last: (String, String, Option<String>, Option<f64>) = sqlx::query_as("SELECT kind, network, tx_signature, usd FROM paper_ledger WHERE agent_id = $1 ORDER BY seq DESC LIMIT 1").bind(agent.id).fetch_one(&state.db).await?;
    assert_eq!((last.0.as_str(), last.1.as_str()), ("buy", "localnet"), "ledger: {last:?}");
    assert!(last.2.is_some() && held > 0, "{last:?} held {held}");
    assert_eq!(last.3, Some(1.0));
    assert_eq!(net.chain.token_balance(&vault_usdc).await?, cash - 1_000_000);

    // The trades tab: the vault's mirror token shows as BONK, and the vault's limits are there.
    let view = crate::trades::trades(State(state.clone()), AuthUser(user), Path(agent.id), axum::extract::Query(crate::wallets::PageQuery { page: None, per_page: None }))
        .await.map_err(|e| anyhow::anyhow!("{e}"))?;
    let v = serde_json::to_value(&view.0)?;
    let cap = &v["capability"];
    assert_eq!((cap["network"].as_str(), cap["real_money"].as_bool(), cap["network_paused"].as_bool()), (Some("localnet"), Some(false), Some(false)), "{cap}");
    assert_eq!(cap["vault"]["max_usdc_per_trade"], 1_000_000);
    assert_eq!(cap["holdings"][0]["mint"], BONK, "{cap}");
    assert!(cap["holdings"][0]["mirror"].is_string());
    assert_eq!(v["trades"]["total"], 1);

    // The agent paid that trade's fee itself, after refilling its gas from the vault.
    let after_buy = net.chain.vault(&vault).await?.unwrap();
    assert_eq!(after_buy.total_gas_lamports, 20_000_000, "one refill from the vault");
    assert!(net.chain.rpc.get_balance(&agent_key).await? > 20_000_000);

    // The leader sells everything: so does the agent, back to USDC.
    paper::on_leader_trades(state, &leader, &[leader_trade(Side::Sell, 600.0, 20_000_000.0)]).await;
    let last: (String, Option<String>, Option<String>) = sqlx::query_as("SELECT kind, tx_signature, note FROM paper_ledger WHERE agent_id = $1 ORDER BY seq DESC LIMIT 1").bind(agent.id).fetch_one(&state.db).await?;
    assert_eq!(last.0, "sell", "ledger: {last:?}");
    assert!(last.1.is_some());
    assert_eq!(net.chain.token_balance(&mirror).await?, 0);
    let view = crate::trades::trades(State(state.clone()), AuthUser(user), Path(agent.id), axum::extract::Query(crate::wallets::PageQuery { page: None, per_page: None }))
        .await.map_err(|e| anyhow::anyhow!("{e}"))?;
    let v = serde_json::to_value(&view.0)?;
    assert_eq!(v["capability"]["holdings"].as_array().map(|h| h.len()), Some(0));
    let rows = v["trades"]["items"].as_array().unwrap();
    assert_eq!(rows.iter().map(|r| r["side"].as_str().unwrap()).collect::<Vec<_>>(), ["sell", "buy"]);
    assert!(rows.iter().all(|r| r["tx_signature"].is_string() && r["leader_signature"].is_string() && r["network"] == "localnet"));

    // One verifiable ledger across paper and localnet.
    let verified = paper::verify(State(state.clone()), AuthUser(user), Path(agent.id)).await.map_err(|e| anyhow::anyhow!("{e}"))?;
    assert_eq!(verified.0["ok"], true, "{}", verified.0);
    // Optionally hand the export to the offline verifier (scripts/verify-ledger.mjs).
    if let Ok(path) = std::env::var("VAULT_TEST_EXPORT") {
        let export = paper::export(State(state.clone()), AuthUser(user), Path(agent.id)).await.map_err(|e| anyhow::anyhow!("{e}"))?;
        std::fs::write(path, serde_json::to_vec_pretty(&export.0)?)?;
    }
    let kinds: Vec<(String, String)> = sqlx::query_as("SELECT kind, network FROM paper_ledger WHERE agent_id = $1 ORDER BY seq").bind(agent.id).fetch_all(&state.db).await?;
    assert_eq!(kinds.iter().map(|(k, n)| format!("{n}:{k}")).collect::<Vec<_>>(), ["localnet:promote", "localnet:resume", "localnet:buy", "localnet:sell"]);
    let _ = paper::stop(State(state.clone()), AuthUser(user), Path(agent.id)).await.map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(())
}
