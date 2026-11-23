//! Thin client for the agent_vault program: PDAs, account decoding and the
//! instructions the backend sends (init_config, set_price, trade).

use anyhow::{anyhow, bail, Result};
use sha2::{Digest, Sha256};
use solana_client::nonblocking::rpc_client::RpcClient;
use solana_sdk::commitment_config::CommitmentConfig;
use solana_sdk::instruction::{AccountMeta, Instruction};
use solana_sdk::pubkey::Pubkey;
use solana_sdk::signature::{Keypair, Signature, Signer};
use solana_sdk::transaction::Transaction;
use std::str::FromStr;

pub const SYSTEM_PROGRAM: Pubkey = solana_sdk::system_program::ID;
pub fn token_program() -> Pubkey { Pubkey::from_str("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA").unwrap() }
pub fn ata_program() -> Pubkey { Pubkey::from_str("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL").unwrap() }

pub struct Chain {
    pub rpc: RpcClient,
    pub program_id: Pubkey,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct VaultState {
    pub address: String,
    pub owner: String,
    pub agent: String,
    pub interval_secs: u64,
    pub max_usdc_per_trade: u64,
    pub active: bool,
    pub last_trade_ts: i64,
    pub total_lamports_spent: u64,
    pub total_usdc_bought: u64,
    pub trades: u64,
    /// Total lamports held, including the rent-exempt reserve.
    pub lamports: u64,
    /// Lamports the agent may still spend.
    pub spendable_lamports: u64,
    pub usdc_balance: u64,
}

#[derive(Debug, Clone)]
pub struct ProgramConfig {
    pub admin: Pubkey,
    pub usdc_mint: Pubkey,
    pub price_usdc_per_sol: u64,
    pub mock: bool,
}

fn discriminator(namespace: &str, name: &str) -> [u8; 8] {
    let hash = Sha256::digest(format!("{namespace}:{name}").as_bytes());
    hash[..8].try_into().unwrap()
}

struct Reader<'a>(&'a [u8]);
impl Reader<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8]> {
        if self.0.len() < n { bail!("account data too short"); }
        let (head, tail) = self.0.split_at(n);
        self.0 = tail;
        Ok(head)
    }
    fn pubkey(&mut self) -> Result<Pubkey> { Ok(Pubkey::new_from_array(self.take(32)?.try_into()?)) }
    fn u64(&mut self) -> Result<u64> { Ok(u64::from_le_bytes(self.take(8)?.try_into()?)) }
    fn i64(&mut self) -> Result<i64> { Ok(i64::from_le_bytes(self.take(8)?.try_into()?)) }
    fn bool(&mut self) -> Result<bool> { Ok(self.take(1)?[0] != 0) }
}

impl Chain {
    pub fn new(rpc_url: &str, program_id: Pubkey) -> Self {
        Self { rpc: RpcClient::new_with_commitment(rpc_url.to_string(), CommitmentConfig::confirmed()), program_id }
    }

    pub fn config_pda(&self) -> Pubkey { Pubkey::find_program_address(&[b"config"], &self.program_id).0 }
    pub fn mock_usdc_pda(&self) -> Pubkey { Pubkey::find_program_address(&[b"mock_usdc"], &self.program_id).0 }
    pub fn vault_pda(&self, owner: &Pubkey, agent: &Pubkey) -> Pubkey {
        Pubkey::find_program_address(&[b"vault", owner.as_ref(), agent.as_ref()], &self.program_id).0
    }
    pub fn ata(owner: &Pubkey, mint: &Pubkey) -> Pubkey {
        Pubkey::find_program_address(&[owner.as_ref(), token_program().as_ref(), mint.as_ref()], &ata_program()).0
    }

    pub async fn program_config(&self) -> Result<Option<ProgramConfig>> {
        let Some(acc) = self.rpc.get_account_with_commitment(&self.config_pda(), CommitmentConfig::confirmed()).await?.value else {
            return Ok(None);
        };
        if acc.data.len() < 8 || acc.data[..8] != discriminator("account", "Config") { bail!("config account has the wrong type"); }
        let mut r = Reader(&acc.data[8..]);
        Ok(Some(ProgramConfig { admin: r.pubkey()?, usdc_mint: r.pubkey()?, price_usdc_per_sol: r.u64()?, mock: r.bool()? }))
    }

    pub async fn vault(&self, address: &Pubkey) -> Result<Option<VaultState>> {
        let Some(acc) = self.rpc.get_account_with_commitment(address, CommitmentConfig::confirmed()).await?.value else {
            return Ok(None);
        };
        if acc.owner != self.program_id { bail!("vault is not owned by the agent_vault program"); }
        if acc.data.len() < 8 || acc.data[..8] != discriminator("account", "Vault") { bail!("account is not a vault"); }
        let mut r = Reader(&acc.data[8..]);
        let owner = r.pubkey()?;
        let agent = r.pubkey()?;
        let interval_secs = r.u64()?;
        let max_usdc_per_trade = r.u64()?;
        let active = r.bool()?;
        let last_trade_ts = r.i64()?;
        let total_lamports_spent = r.u64()?;
        let total_usdc_bought = r.u64()?;
        let trades = r.u64()?;
        let rent = self.rpc.get_minimum_balance_for_rent_exemption(acc.data.len()).await?;
        let usdc_balance = match self.program_config().await? {
            Some(cfg) => self
                .rpc
                .get_token_account_balance(&Self::ata(address, &cfg.usdc_mint))
                .await
                .ok()
                .and_then(|b| b.amount.parse().ok())
                .unwrap_or(0),
            None => 0,
        };
        Ok(Some(VaultState {
            address: address.to_string(),
            owner: owner.to_string(),
            agent: agent.to_string(),
            interval_secs,
            max_usdc_per_trade,
            active,
            last_trade_ts,
            total_lamports_spent,
            total_usdc_bought,
            trades,
            lamports: acc.lamports,
            spendable_lamports: acc.lamports.saturating_sub(rent),
            usdc_balance,
        }))
    }

    async fn send(&self, ixs: &[Instruction], payer: &Keypair, signers: &[&Keypair]) -> Result<Signature> {
        let blockhash = self.rpc.get_latest_blockhash().await?;
        let mut all: Vec<&Keypair> = vec![payer];
        all.extend(signers.iter().copied().filter(|k| k.pubkey() != payer.pubkey()));
        let tx = Transaction::new_signed_with_payer(ixs, Some(&payer.pubkey()), &all, blockhash);
        self.rpc.send_and_confirm_transaction(&tx).await.map_err(|e| anyhow!(describe_rpc_error(&e)))
    }

    /// Creates the config PDA and mock USDC mint if they do not exist yet.
    pub async fn ensure_config(&self, admin: &Keypair, price: u64) -> Result<ProgramConfig> {
        if let Some(cfg) = self.program_config().await? {
            return Ok(cfg);
        }
        let mut data = discriminator("global", "init_config").to_vec();
        data.extend_from_slice(&price.to_le_bytes());
        let ix = Instruction {
            program_id: self.program_id,
            accounts: vec![
                AccountMeta::new(admin.pubkey(), true),
                AccountMeta::new(self.config_pda(), false),
                AccountMeta::new(self.mock_usdc_pda(), false),
                AccountMeta::new_readonly(token_program(), false),
                AccountMeta::new_readonly(SYSTEM_PROGRAM, false),
            ],
            data,
        };
        self.send(&[ix], admin, &[]).await?;
        self.program_config().await?.ok_or_else(|| anyhow!("config missing after init"))
    }

    pub async fn set_price(&self, admin: &Keypair, price: u64) -> Result<Signature> {
        let mut data = discriminator("global", "set_price").to_vec();
        data.extend_from_slice(&price.to_le_bytes());
        let ix = Instruction {
            program_id: self.program_id,
            accounts: vec![AccountMeta::new_readonly(admin.pubkey(), true), AccountMeta::new(self.config_pda(), false)],
            data,
        };
        self.send(&[ix], admin, &[]).await
    }

    /// Agent-signed buy of `usdc_amount` USDC base units; the platform key pays the fee.
    pub async fn trade(&self, fee_payer: &Keypair, agent: &Keypair, vault: &Pubkey, usdc_mint: &Pubkey, usdc_amount: u64) -> Result<Signature> {
        let mut data = discriminator("global", "trade").to_vec();
        data.extend_from_slice(&usdc_amount.to_le_bytes());
        let ix = Instruction {
            program_id: self.program_id,
            accounts: vec![
                AccountMeta::new_readonly(agent.pubkey(), true),
                AccountMeta::new(*vault, false),
                AccountMeta::new(self.config_pda(), false),
                AccountMeta::new(*usdc_mint, false),
                AccountMeta::new(Self::ata(vault, usdc_mint), false),
                AccountMeta::new_readonly(token_program(), false),
            ],
            data,
        };
        self.send(&[ix], fee_payer, &[agent]).await
    }
}

/// Pulls the Anchor error message out of simulation logs when there is one.
fn describe_rpc_error(e: &solana_client::client_error::ClientError) -> String {
    let text = e.to_string();
    if let Some(i) = text.find("Error Message: ") {
        let rest = &text[i + 15..];
        return rest.split(['.', '"', '\n']).next().unwrap_or(rest).trim().to_string();
    }
    text
}
