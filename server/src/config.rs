use anyhow::{bail, Context, Result};
use solana_sdk::pubkey::Pubkey;
use std::str::FromStr;

pub struct Config {
    pub bind_addr: String,
    pub database_url: String,
    pub cors_origins: Vec<String>,
    /// The vault program, deployed at the same address on every network.
    pub program_id: Pubkey,
    /// 32-byte key that encrypts agent secrets at rest.
    pub agent_master_key: [u8; 32],
    /// Used when no live price can be fetched (USDC base units per SOL).
    pub fallback_price: u64,
    pub max_agents_per_user: i64,
    /// Addresses allowed into /admin (lowercase), from ADMIN_EMAILS.
    pub admin_emails: Vec<String>,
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
        Ok(Self {
            bind_addr: std::env::var("BIND_ADDR").unwrap_or_else(|_| "0.0.0.0:8080".into()),
            database_url: env("DATABASE_URL")?,
            cors_origins: std::env::var("CORS_ORIGINS")
                .unwrap_or_else(|_| "http://localhost:5173".into())
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            program_id: Pubkey::from_str(&env("PROGRAM_ID")?).context("PROGRAM_ID")?,
            agent_master_key: master.try_into().unwrap(),
            fallback_price: std::env::var("SOL_PRICE_FALLBACK_USDC")
                .ok()
                .and_then(|v| v.parse::<f64>().ok())
                .map(|usd| (usd * 1_000_000.0) as u64)
                .unwrap_or(150_000_000),
            max_agents_per_user: 4,
            admin_emails: std::env::var("ADMIN_EMAILS").unwrap_or_default().split(',')
                .map(|e| e.trim().to_lowercase()).filter(|e| !e.is_empty()).collect(),
            scheduler_tick_ms: 2000,
        })
    }
}
