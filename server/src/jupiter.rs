//! Jupiter's swap API, for routes the vault program executes itself.
//!
//! The quote and the swap instruction are built with the vault (a PDA) as the
//! user. Jupiter's setup and cleanup instructions are dropped: they would make
//! the vault pay for accounts, and wrapping SOL happens in the vault program.
//! The caller creates the destination account and wraps the route in
//! `swap_jupiter`, which checks the outcome on-chain.

use crate::market::jup_base;
use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use serde_json::{json, Value};
use solana_sdk::instruction::AccountMeta;
use solana_sdk::pubkey::Pubkey;
use std::time::Duration;

/// Route accounts above this make the vault's wrapping transaction too large.
const MAX_ROUTE_ACCOUNTS: u32 = 40;

#[derive(Debug, Clone)]
pub struct Route {
    pub accounts: Vec<AccountMeta>,
    pub data: Vec<u8>,
    pub lookup_tables: Vec<Pubkey>,
    pub in_amount: u64,
    /// Expected output, and the least the swap may return (after slippage).
    pub out_amount: u64,
    pub min_out: u64,
}

fn amount(v: &Value, field: &str) -> Result<u64> {
    v[field].as_str().and_then(|s| s.parse().ok()).ok_or_else(|| anyhow!("Jupiter quote has no {field}"))
}

/// Quotes `amount` base units of `input` into `output` and returns the swap
/// instruction for `user` (the vault).
pub async fn route(http: &reqwest::Client, input: &Pubkey, output: &Pubkey, amount_in: u64, slippage_bps: u32, user: &Pubkey) -> Result<Route> {
    let base = jup_base();
    let quote: Value = http
        .get(format!("{base}/swap/v1/quote"))
        .query(&[
            ("inputMint", input.to_string()),
            ("outputMint", output.to_string()),
            ("amount", amount_in.to_string()),
            ("slippageBps", slippage_bps.to_string()),
            ("maxAccounts", MAX_ROUTE_ACCOUNTS.to_string()),
            ("restrictIntermediateTokens", "true".into()),
        ])
        .timeout(Duration::from_secs(15))
        .send().await?.error_for_status().context("Jupiter quote")?.json().await?;
    let body = json!({
        "quoteResponse": quote,
        "userPublicKey": user.to_string(),
        "wrapAndUnwrapSol": false,
        "useSharedAccounts": true,
        "skipUserAccountsRpcCalls": true,
    });
    let ixs: Value = http
        .post(format!("{base}/swap/v1/swap-instructions"))
        .json(&body)
        .timeout(Duration::from_secs(15))
        .send().await?.error_for_status().context("Jupiter swap-instructions")?.json().await?;
    if let Some(e) = ixs.get("error") {
        bail!("Jupiter: {e}");
    }
    let swap = &ixs["swapInstruction"];
    if swap["programId"].as_str() != Some(&crate::chain::jupiter_program().to_string()) {
        bail!("Jupiter returned a swap for another program");
    }
    let accounts = swap["accounts"].as_array().ok_or_else(|| anyhow!("no swap accounts"))?
        .iter()
        .map(|a| -> Result<AccountMeta> {
            let pubkey: Pubkey = a["pubkey"].as_str().unwrap_or_default().parse().context("route account")?;
            Ok(AccountMeta { pubkey, is_signer: a["isSigner"].as_bool().unwrap_or(false), is_writable: a["isWritable"].as_bool().unwrap_or(false) })
        })
        .collect::<Result<_>>()?;
    let data = base64::engine::general_purpose::STANDARD.decode(swap["data"].as_str().unwrap_or_default()).context("route data")?;
    let lookup_tables = ixs["addressLookupTableAddresses"].as_array().map(|a| a.iter().filter_map(|t| t.as_str()?.parse().ok()).collect()).unwrap_or_default();
    Ok(Route { accounts, data, lookup_tables, in_amount: amount(&quote, "inAmount")?, out_amount: amount(&quote, "outAmount")?, min_out: amount(&quote, "otherAmountThreshold")? })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Read-only: asks Jupiter's live API for a 1 USDC → BONK route for a vault
    /// PDA and checks it is shaped for `swap_jupiter` (opt-in: `cargo test jupiter -- --ignored`).
    #[tokio::test]
    #[ignore]
    async fn live_route_is_shaped_for_the_vault() {
        let http = reqwest::Client::new();
        let program: Pubkey = "6SduG7xMxjzcBX9GWfpnF2Cfq1nBJpygsKRTCqTqP7Gu".parse().unwrap();
        let vault = Pubkey::find_program_address(&[b"vault", Pubkey::new_unique().as_ref(), Pubkey::new_unique().as_ref()], &program).0;
        let usdc = crate::chain::mainnet_usdc();
        let bonk: Pubkey = "DezXAZ8z7PnrnRJjz3wXBoRgixCa6xjnB7YaB1pPB263".parse().unwrap();
        let r = route(&http, &usdc, &bonk, 1_000_000, 100, &vault).await.unwrap();
        assert_eq!(r.in_amount, 1_000_000);
        assert!(r.min_out > 0 && r.min_out <= r.out_amount, "{} {}", r.min_out, r.out_amount);
        // The vault is the route's user (the only signer), and its token accounts are in the route.
        let signers: Vec<_> = r.accounts.iter().filter(|a| a.is_signer).map(|a| a.pubkey).collect();
        assert_eq!(signers, vec![vault]);
        let usdc_ata = crate::chain::Chain::ata(&vault, &usdc);
        assert!(r.accounts.iter().any(|a| a.pubkey == usdc_ata && a.is_writable), "the vault's USDC account is in the route");
        assert!(r.accounts.len() <= MAX_ROUTE_ACCOUNTS as usize + 12, "{} accounts", r.accounts.len());
        eprintln!("route: {} accounts, {} lookup tables, out {} (min {})", r.accounts.len(), r.lookup_tables.len(), r.out_amount, r.min_out);
    }
}
