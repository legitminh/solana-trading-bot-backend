use anyhow::{bail, Context, Result};
use solana_sdk::pubkey::Pubkey;
use solana_sdk::signature::{read_keypair_file, Keypair};
use std::str::FromStr;

pub struct Config {
    pub bind_addr: String,
    pub database_url: String,
    pub cors_origins: Vec<String>,
    pub rpc_url: String,
    /// localnet | devnet | mainnet-beta
    pub cluster: String,
    pub program_id: Pubkey,
    /// Pays transaction fees for agent trades and administers the program config.
    pub platform: Keypair,
    /// 32-byte key that encrypts agent secrets at rest.
    pub agent_master_key: [u8; 32],
    /// Used when no live price can be fetched (USDC base units per SOL).
    pub fallback_price: u64,
    pub max_agents_per_user: i64,
    pub scheduler_tick_ms: u64,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let env = |k: &str| std::env::var(k).with_context(|| format!("{k} is not set"));
        let master_hex = env("AGENT_MASTER_KEY")?;
        let master = hex::decode(master_hex.trim()).context("AGENT_MASTER_KEY must be hex")?;
        if master.len() != 32 {
            bail!("AGENT_MASTER_KEY must be 32 bytes (64 hex characters)");
        }
        let platform_path = env("PLATFORM_KEYPAIR")?;
        let platform = read_keypair_file(&platform_path)
            .map_err(|e| anyhow::anyhow!("reading PLATFORM_KEYPAIR {platform_path}: {e}"))?;
        Ok(Self {
            bind_addr: std::env::var("BIND_ADDR").unwrap_or_else(|_| "0.0.0.0:8080".into()),
            database_url: env("DATABASE_URL")?,
            cors_origins: std::env::var("CORS_ORIGINS")
                .unwrap_or_else(|_| "http://localhost:5173".into())
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            rpc_url: std::env::var("SOLANA_RPC_URL").unwrap_or_else(|_| "http://127.0.0.1:8899".into()),
            cluster: std::env::var("SOLANA_CLUSTER").unwrap_or_else(|_| "localnet".into()),
            program_id: Pubkey::from_str(&env("PROGRAM_ID")?).context("PROGRAM_ID")?,
            platform,
            agent_master_key: master.try_into().unwrap(),
            fallback_price: std::env::var("SOL_PRICE_FALLBACK_USDC")
                .ok()
                .and_then(|v| v.parse::<f64>().ok())
                .map(|usd| (usd * 1_000_000.0) as u64)
                .unwrap_or(150_000_000),
            max_agents_per_user: 4,
            scheduler_tick_ms: 2000,
        })
    }
}
