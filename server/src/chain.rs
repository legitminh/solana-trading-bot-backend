//! Thin client for the agent_vault program: PDAs, account decoding and the
//! instructions the backend sends (config setup, prices, pausing, and the
//! agent's trades and swaps).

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
pub fn jupiter_program() -> Pubkey { Pubkey::from_str("JUP6LkbZbjS1jKKwapdHNy74zcZ3tLUZoi5QNyVTaV4").unwrap() }
pub fn native_mint() -> Pubkey { Pubkey::from_str("So11111111111111111111111111111111111111112").unwrap() }
/// Pyth's sponsored SOL/USD price account (the same address on mainnet and devnet).
pub fn pyth_sol_usd() -> Pubkey { Pubkey::from_str("7UVimffxr9ow1uXYxsr4LHAcV58mLzhmwaeKvJ1pjLiE").unwrap() }
fn pyth_receiver() -> Pubkey { Pubkey::from_str("rec5EKMGg6MxZYaMdyBfgwp4d5rB9T1VQH5pJv5LtFJ").unwrap() }
const SOL_USD_FEED_ID: &str = "ef0d8b6fda2ceba41da15d4095d1da392a0d2f8ed0c6c7bc0f4cfac8c280b56d";

/// Gas rules, as the vault program enforces them: refill only below
/// GAS_LOW_LAMPORTS, at most GAS_REFILL_MAX_LAMPORTS, once per GAS_REFILL_EVERY_SECS.
pub const GAS_LOW_LAMPORTS: u64 = 5_000_000;
pub const GAS_REFILL_MAX_LAMPORTS: u64 = 20_000_000;
pub const GAS_REFILL_EVERY_SECS: i64 = 3_600;

/// Circle's USDC on mainnet: the cash of every mainnet vault.
pub fn mainnet_usdc() -> Pubkey { Pubkey::from_str("EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v").unwrap() }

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
    /// USDC spent on buys (vault v2).
    pub total_usdc_spent: u64,
    /// The last gas refill to the agent's key, and all gas it took.
    pub last_gas_ts: i64,
    pub total_gas_lamports: u64,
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
    /// Admin kill switch: no agent trades on this network while set.
    pub paused: bool,
}

pub(crate) fn discriminator(namespace: &str, name: &str) -> [u8; 8] {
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
        let (admin, usdc_mint, price_usdc_per_sol, mock) = (r.pubkey()?, r.pubkey()?, r.u64()?, r.bool()?);
        // A v1 config has no pause flag (and the v2 program cannot read it; see the README).
        let paused = r.bool().unwrap_or(false);
        Ok(Some(ProgramConfig { admin, usdc_mint, price_usdc_per_sol, mock, paused }))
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
        let total_usdc_spent = r.u64().unwrap_or(0);
        let last_gas_ts = r.i64().unwrap_or(0);
        let total_gas_lamports = r.u64().unwrap_or(0);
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
            total_usdc_spent,
            last_gas_ts,
            total_gas_lamports,
            lamports: acc.lamports,
            spendable_lamports: acc.lamports.saturating_sub(rent),
            usdc_balance,
        }))
    }

    pub(crate) async fn send(&self, ixs: &[Instruction], payer: &Keypair, signers: &[&Keypair]) -> Result<Signature> {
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

    /// A token account address for any token program (SPL Token or Token-2022).
    pub fn ata_for(owner: &Pubkey, mint: &Pubkey, token_program: &Pubkey) -> Pubkey {
        Pubkey::find_program_address(&[owner.as_ref(), token_program.as_ref(), mint.as_ref()], &ata_program()).0
    }

    /// Creates `owner`'s token account for `mint` if missing; `payer` pays rent.
    pub fn create_ata_idempotent(payer: &Pubkey, owner: &Pubkey, mint: &Pubkey, token_program: &Pubkey) -> Instruction {
        Instruction {
            program_id: ata_program(),
            accounts: vec![
                AccountMeta::new(*payer, true),
                AccountMeta::new(Self::ata_for(owner, mint, token_program), false),
                AccountMeta::new_readonly(*owner, false),
                AccountMeta::new_readonly(*mint, false),
                AccountMeta::new_readonly(SYSTEM_PROGRAM, false),
                AccountMeta::new_readonly(*token_program, false),
            ],
            data: vec![1],
        }
    }

    /// A token account's balance in base units; 0 when it does not exist.
    pub async fn token_balance(&self, account: &Pubkey) -> Result<u64> {
        match self.rpc.get_token_account_balance(account).await {
            Ok(b) => Ok(b.amount.parse()?),
            Err(e) if e.to_string().contains("could not find account") || e.to_string().contains("Invalid param") => Ok(0),
            Err(e) => Err(e.into()),
        }
    }

    /// Sends a version 0 transaction that may use address lookup tables (Jupiter routes do).
    pub async fn send_v0(&self, ixs: &[Instruction], payer: &Keypair, signers: &[&Keypair], lookup_tables: &[Pubkey]) -> Result<Signature> {
        use solana_sdk::address_lookup_table::state::AddressLookupTable;
        use solana_sdk::address_lookup_table::AddressLookupTableAccount;
        use solana_sdk::message::{v0, VersionedMessage};
        use solana_sdk::transaction::VersionedTransaction;
        let mut tables = Vec::new();
        for key in lookup_tables {
            let acc = self.rpc.get_account(key).await?;
            let table = AddressLookupTable::deserialize(&acc.data).map_err(|e| anyhow!("lookup table {key}: {e}"))?;
            tables.push(AddressLookupTableAccount { key: *key, addresses: table.addresses.to_vec() });
        }
        let blockhash = self.rpc.get_latest_blockhash().await?;
        let message = v0::Message::try_compile(&payer.pubkey(), ixs, &tables, blockhash)?;
        let mut all: Vec<&Keypair> = vec![payer];
        all.extend(signers.iter().copied().filter(|k| k.pubkey() != payer.pubkey()));
        let tx = VersionedTransaction::try_new(VersionedMessage::V0(message), &all)?;
        self.rpc.send_and_confirm_transaction(&tx).await.map_err(|e| anyhow!(describe_rpc_error(&e)))
    }

    /// Mainnet: creates the config PDA around real USDC if it does not exist yet.
    /// Swaps there go through Jupiter; the SOL price only caps SOL→USDC conversions.
    pub async fn ensure_live_config(&self, admin: &Keypair, price: u64) -> Result<ProgramConfig> {
        if let Some(cfg) = self.program_config().await? {
            if cfg.mock { bail!("this network's program config is a mock config; mainnet needs a live one"); }
            return Ok(cfg);
        }
        let mut data = discriminator("global", "init_live_config").to_vec();
        data.extend_from_slice(&price.to_le_bytes());
        let ix = Instruction {
            program_id: self.program_id,
            accounts: vec![
                AccountMeta::new(admin.pubkey(), true),
                AccountMeta::new(self.config_pda(), false),
                AccountMeta::new_readonly(mainnet_usdc(), false),
                AccountMeta::new_readonly(SYSTEM_PROGRAM, false),
            ],
            data,
        };
        self.send(&[ix], admin, &[]).await?;
        self.program_config().await?.ok_or_else(|| anyhow!("config missing after init"))
    }

    /// Admin kill switch for every agent trade on this network.
    pub async fn set_paused(&self, admin: &Keypair, paused: bool) -> Result<Signature> {
        let mut data = discriminator("global", "set_paused").to_vec();
        data.push(paused as u8);
        let ix = Instruction {
            program_id: self.program_id,
            accounts: vec![AccountMeta::new_readonly(admin.pubkey(), true), AccountMeta::new(self.config_pda(), false)],
            data,
        };
        self.send(&[ix], admin, &[]).await
    }

    pub fn mirror_mint(&self, mainnet_mint: &Pubkey) -> Pubkey {
        Pubkey::find_program_address(&[b"mirror", mainnet_mint.as_ref()], &self.program_id).0
    }

    /// Test networks: a buy (`buy`) or sell of the mirror token of `mainnet_mint`.
    /// The admin (platform key) co-signs `amount_out`, which it priced from mainnet.
    #[allow(clippy::too_many_arguments)]
    pub async fn swap_mock(&self, admin: &Keypair, agent: &Keypair, vault: &Pubkey, usdc_mint: &Pubkey, buy: bool,
        mainnet_mint: &Pubkey, decimals: u8, amount_in: u64, amount_out: u64) -> Result<Signature> {
        let mirror = self.mirror_mint(mainnet_mint);
        let mut data = discriminator("global", "swap_mock").to_vec();
        data.push(if buy { 0 } else { 1 });
        data.extend_from_slice(mainnet_mint.as_ref());
        data.push(decimals);
        data.extend_from_slice(&amount_in.to_le_bytes());
        data.extend_from_slice(&amount_out.to_le_bytes());
        let ix = Instruction {
            program_id: self.program_id,
            accounts: vec![
                AccountMeta::new_readonly(agent.pubkey(), true),
                AccountMeta::new(admin.pubkey(), true),
                AccountMeta::new(*vault, false),
                AccountMeta::new_readonly(self.config_pda(), false),
                AccountMeta::new(*usdc_mint, false),
                AccountMeta::new(Self::ata(vault, usdc_mint), false),
                AccountMeta::new(mirror, false),
                AccountMeta::new(Self::ata(vault, &mirror), false),
                AccountMeta::new_readonly(token_program(), false),
                AccountMeta::new_readonly(ata_program(), false),
                AccountMeta::new_readonly(SYSTEM_PROGRAM, false),
            ],
            data,
        };
        // The agent pays the fee from its gas; the admin co-signs the price and pays mirror-token rent.
        self.send(&[ix], agent, &[admin]).await
    }

    /// Moves vault SOL into the vault's own wrapped-SOL account (the payer funds
    /// that account the first time), ready for a Jupiter SOL→USDC swap.
    pub fn wrap_sol_ix(&self, payer: &Pubkey, agent: &Pubkey, vault: &Pubkey, lamports: u64) -> Instruction {
        let mut data = discriminator("global", "wrap_sol").to_vec();
        data.extend_from_slice(&lamports.to_le_bytes());
        Instruction {
            program_id: self.program_id,
            accounts: vec![
                AccountMeta::new(*payer, true),
                AccountMeta::new_readonly(*agent, true),
                AccountMeta::new(*vault, false),
                AccountMeta::new_readonly(self.config_pda(), false),
                AccountMeta::new_readonly(native_mint(), false),
                AccountMeta::new(Self::ata(vault, &native_mint()), false),
                AccountMeta::new_readonly(token_program(), false),
                AccountMeta::new_readonly(ata_program(), false),
                AccountMeta::new_readonly(SYSTEM_PROGRAM, false),
            ],
            data,
        }
    }

    /// Mainnet: the vault's swap through Jupiter. `route` is the account list and
    /// `route_data` the instruction data of Jupiter's swap instruction, built with
    /// the vault as the user; the program checks the outcome against `amount_in`
    /// and `min_out`.
    pub fn swap_jupiter_ix(&self, agent: &Pubkey, vault: &Pubkey, source: &Pubkey, destination: &Pubkey,
        amount_in: u64, min_out: u64, route: &[AccountMeta], route_data: &[u8]) -> Instruction {
        let mut data = discriminator("global", "swap_jupiter").to_vec();
        data.extend_from_slice(&amount_in.to_le_bytes());
        data.extend_from_slice(&min_out.to_le_bytes());
        data.extend_from_slice(&(route_data.len() as u32).to_le_bytes());
        data.extend_from_slice(route_data);
        let mut accounts = vec![
            AccountMeta::new_readonly(*agent, true),
            AccountMeta::new(*vault, false),
            AccountMeta::new_readonly(self.config_pda(), false),
            AccountMeta::new(*source, false),
            AccountMeta::new(*destination, false),
            AccountMeta::new_readonly(jupiter_program(), false),
            AccountMeta::new_readonly(pyth_sol_usd(), false),
        ];
        // The route's own signer flags are dropped: only the vault signs, inside the program.
        accounts.extend(route.iter().map(|m| AccountMeta { pubkey: m.pubkey, is_signer: false, is_writable: m.is_writable }));
        Instruction { program_id: self.program_id, accounts, data }
    }

    /// Agent-signed buy of `usdc_amount` mock USDC with vault SOL; the agent pays the fee from its gas.
    pub async fn trade(&self, agent: &Keypair, vault: &Pubkey, usdc_mint: &Pubkey, usdc_amount: u64) -> Result<Signature> {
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
        self.send(&[ix], agent, &[]).await
    }

    /// Moves `lamports` of the vault's SOL to the agent's key for transaction fees.
    pub fn refill_gas_ix(&self, agent: &Pubkey, vault: &Pubkey, lamports: u64) -> Instruction {
        let mut data = discriminator("global", "refill_gas").to_vec();
        data.extend_from_slice(&lamports.to_le_bytes());
        Instruction {
            program_id: self.program_id,
            accounts: vec![AccountMeta::new(*agent, true), AccountMeta::new(*vault, false), AccountMeta::new_readonly(self.config_pda(), false)],
            data,
        }
    }

    /// Tops the agent's key up from the vault when it is low and the vault allows
    /// it; returns the refill's transaction, if one was sent. The agent pays the fee.
    pub async fn ensure_gas(&self, agent: &Keypair, vault: &VaultState) -> Result<Option<Signature>> {
        let have = self.rpc.get_balance(&agent.pubkey()).await?;
        let now = chrono::Utc::now().timestamp();
        let can = have < GAS_LOW_LAMPORTS && vault.active
            && (vault.last_gas_ts == 0 || now - vault.last_gas_ts >= GAS_REFILL_EVERY_SECS);
        let amount = GAS_REFILL_MAX_LAMPORTS.min(vault.spendable_lamports);
        if !can || amount < 100_000 {
            if have < 10_000 {
                bail!("out of gas: the agent's key has {have} lamports; deposit SOL into the vault for gas");
            }
            return Ok(None);
        }
        let vault_key: Pubkey = vault.address.parse()?;
        Ok(Some(self.send(&[self.refill_gas_ix(&agent.pubkey(), &vault_key, amount)], agent, &[]).await?))
    }

    /// Returns what is left in the agent's key to `owner`, keeping the fee (after a vault closes).
    pub async fn sweep_gas(&self, agent: &Keypair, owner: &Pubkey) -> Result<Option<Signature>> {
        let have = self.rpc.get_balance(&agent.pubkey()).await?;
        let fee = 5_000;
        if have <= fee * 2 {
            return Ok(None);
        }
        let ix = solana_sdk::system_instruction::transfer(&agent.pubkey(), owner, have - fee);
        Ok(Some(self.send(&[ix], agent, &[]).await?))
    }

    /// The SOL/USD price in USDC base units, from Pyth's price account on this network.
    pub async fn pyth_sol_price(&self) -> Result<u64> {
        let acc = self.rpc.get_account(&pyth_sol_usd()).await?;
        parse_pyth_sol_price(&acc.owner, &acc.data, chrono::Utc::now().timestamp())
    }
}

/// Reads a Pyth `PriceUpdateV2` SOL/USD account the way the vault program does:
/// Pyth's receiver owns it, it is fully verified, and at most ten minutes old.
pub fn parse_pyth_sol_price(owner: &Pubkey, data: &[u8], now: i64) -> Result<u64> {
    if *owner != pyth_receiver() || data.len() < 8 + 32 + 1 || data[..8] != discriminator("account", "PriceUpdateV2") || data[40] != 1 {
        bail!("not a verified Pyth price account");
    }
    let at = 41;
    if data.len() < at + 32 + 28 || hex::encode(&data[at..at + 32]) != SOL_USD_FEED_ID {
        bail!("not the SOL/USD feed");
    }
    let price = i64::from_le_bytes(data[at + 32..at + 40].try_into()?);
    let exponent = i32::from_le_bytes(data[at + 48..at + 52].try_into()?);
    let published = i64::from_le_bytes(data[at + 52..at + 60].try_into()?);
    if now - published > 600 || price <= 0 {
        bail!("the Pyth SOL price is stale or invalid");
    }
    let shift = exponent + 6;
    Ok(if shift >= 0 { price as u64 * 10u64.pow(shift as u32) } else { price as u64 / 10u64.pow((-shift) as u32) })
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

#[cfg(test)]
mod tests {
    use super::*;

    fn price_account(full: bool, feed: &str, price: i64, expo: i32, published: i64) -> Vec<u8> {
        let mut d = discriminator("account", "PriceUpdateV2").to_vec();
        d.extend_from_slice(&[7; 32]);
        if full { d.push(1) } else { d.extend_from_slice(&[0, 3]) }
        d.extend_from_slice(&hex::decode(feed).unwrap());
        d.extend_from_slice(&price.to_le_bytes());
        d.extend_from_slice(&1u64.to_le_bytes());
        d.extend_from_slice(&expo.to_le_bytes());
        d.extend_from_slice(&published.to_le_bytes());
        d.extend_from_slice(&[0; 32]);
        d
    }

    #[test]
    fn reads_only_fresh_verified_pyth_sol_prices() {
        let now = 1_765_000_000;
        let ok = price_account(true, SOL_USD_FEED_ID, 59_35194371, -8, now - 48);
        assert_eq!(parse_pyth_sol_price(&pyth_receiver(), &ok, now).unwrap(), 59_351_943); // $59.351943 in USDC units
        assert!(parse_pyth_sol_price(&Pubkey::new_unique(), &ok, now).is_err());
        assert!(parse_pyth_sol_price(&pyth_receiver(), &price_account(false, SOL_USD_FEED_ID, 1, -8, now), now).is_err());
        assert!(parse_pyth_sol_price(&pyth_receiver(), &price_account(true, &"00".repeat(32), 1, -8, now), now).is_err());
        assert!(parse_pyth_sol_price(&pyth_receiver(), &price_account(true, SOL_USD_FEED_ID, 1, -8, now - 601), now).is_err());
    }

    /// Runs the backend's instruction builders against a real validator with the
    /// vault program loaded (opt-in: `VAULT_TEST_RPC=http://127.0.0.1:8899 cargo test -- --ignored`).
    /// Set `VAULT_TEST_ADMIN` to the config admin's keypair file when the config already exists.
    #[tokio::test]
    #[ignore]
    async fn builders_match_the_deployed_program() {
        let rpc_url = std::env::var("VAULT_TEST_RPC").expect("set VAULT_TEST_RPC");
        let program = Pubkey::from_str("6SduG7xMxjzcBX9GWfpnF2Cfq1nBJpygsKRTCqTqP7Gu").unwrap();
        let chain = Chain::new(&rpc_url, program);
        let admin = match std::env::var("VAULT_TEST_ADMIN") {
            Ok(path) => solana_sdk::signature::read_keypair_file(&path).expect("VAULT_TEST_ADMIN keypair"),
            Err(_) => Keypair::new(),
        };
        let (owner, agent) = (Keypair::new(), Keypair::new());
        for k in [&admin, &owner] {
            let sig = chain.rpc.request_airdrop(&k.pubkey(), 10_000_000_000).await.unwrap();
            while !chain.rpc.confirm_transaction(&sig).await.unwrap() { tokio::time::sleep(std::time::Duration::from_millis(200)).await; }
        }
        // A fresh validator has no config yet; an existing one keeps its own admin.
        let cfg = chain.ensure_config(&admin, 150_000_000).await.unwrap();
        assert!(cfg.mock && !cfg.paused);
        assert_eq!(cfg.admin, admin.pubkey(), "the config belongs to another admin: set VAULT_TEST_ADMIN to its keypair");

        let vault = chain.vault_pda(&owner.pubkey(), &agent.pubkey());
        let ix = |name: &str, args: &[u8], accounts: Vec<AccountMeta>| {
            let mut data = discriminator("global", name).to_vec();
            data.extend_from_slice(args);
            Instruction { program_id: program, accounts, data }
        };
        let mut limits = 10u64.to_le_bytes().to_vec();
        limits.extend_from_slice(&1_000_000u64.to_le_bytes());
        let create = ix("create_vault", &limits, vec![
            AccountMeta::new(owner.pubkey(), true), AccountMeta::new_readonly(agent.pubkey(), false), AccountMeta::new_readonly(chain.config_pda(), false),
            AccountMeta::new_readonly(cfg.usdc_mint, false), AccountMeta::new(vault, false), AccountMeta::new(Chain::ata(&vault, &cfg.usdc_mint), false),
            AccountMeta::new_readonly(token_program(), false), AccountMeta::new_readonly(ata_program(), false), AccountMeta::new_readonly(SYSTEM_PROGRAM, false),
        ]);
        let deposit = ix("deposit", &1_000_000_000u64.to_le_bytes(), vec![
            AccountMeta::new(owner.pubkey(), true), AccountMeta::new(vault, false), AccountMeta::new_readonly(SYSTEM_PROGRAM, false),
        ]);
        let mut on = limits.clone();
        on.push(1);
        let activate = ix("configure", &on, vec![AccountMeta::new(owner.pubkey(), true), AccountMeta::new(vault, false)]);
        chain.send(&[create, deposit, activate], &owner, &[]).await.unwrap();

        // The agent pays its own fees: give it a little gas, as the owner's setup does.
        chain.send(&[solana_sdk::system_instruction::transfer(&owner.pubkey(), &agent.pubkey(), 3_000_000)], &owner, &[]).await.unwrap();
        // SOL → mock USDC, then a mock buy and sell of a mainnet token's mirror.
        chain.trade(&agent, &vault, &cfg.usdc_mint, 1_000_000).await.unwrap();
        let bonk = Pubkey::new_unique();
        chain.swap_mock(&admin, &agent, &vault, &cfg.usdc_mint, true, &bonk, 5, 400_000, 123_456).await.unwrap_err(); // too soon: 10 s interval
        tokio::time::sleep(std::time::Duration::from_secs(11)).await;
        chain.swap_mock(&admin, &agent, &vault, &cfg.usdc_mint, true, &bonk, 5, 400_000, 123_456).await.unwrap();
        chain.swap_mock(&admin, &agent, &vault, &cfg.usdc_mint, false, &bonk, 5, 123_456, 500_000).await.unwrap();

        let v = chain.vault(&vault).await.unwrap().unwrap();
        assert_eq!((v.trades, v.total_usdc_spent, v.usdc_balance), (3, 400_000, 1_100_000));
        let mirror = chain.rpc.get_token_account_balance(&Chain::ata(&vault, &chain.mirror_mint(&bonk))).await.unwrap();
        assert_eq!(mirror.amount, "0");

        // The admin can pause the network; the agent then cannot trade.
        chain.set_paused(&admin, true).await.unwrap();
        assert!(chain.program_config().await.unwrap().unwrap().paused);
        tokio::time::sleep(std::time::Duration::from_secs(11)).await;
        let err = chain.trade(&agent, &vault, &cfg.usdc_mint, 1_000_000).await.unwrap_err().to_string();
        assert!(err.contains("paused"), "{err}");
        chain.set_paused(&admin, false).await.unwrap();
    }
}
