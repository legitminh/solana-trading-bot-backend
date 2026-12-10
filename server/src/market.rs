//! Market data: wallet swap history (Helius, or plain RPC as a fallback), the
//! SOL/USD daily price series, and current token prices / quotes (Jupiter).
//!
//! Both history sources reduce a transaction to the wallet's balance changes
//! per mint, and one classifier turns those into a trade, so the two produce
//! identical trades for the same transaction.

use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, NaiveDate, Utc};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

pub const WSOL: &str = "So11111111111111111111111111111111111111112";
pub const USDC: &str = "EPjFWdd5AufqSSqeM2qFxwEZ8TBBNuR5f7FAxNrCo4Hz";
pub const USDT: &str = "Es9vMFrzaCERmJfrF4H7YVU2tDDf7RWa6ZnPb1Nh6kmH";

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Buy,
    Sell,
}

impl Side {
    pub fn as_str(&self) -> &'static str {
        match self { Side::Buy => "buy", Side::Sell => "sell" }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Quote {
    SOL,
    USD,
}

/// A swap of one token against SOL or a USD stablecoin.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Trade {
    pub signature: String,
    pub ts: DateTime<Utc>,
    pub side: Side,
    pub mint: String,
    pub token_amount: f64,
    pub quote: Quote,
    pub quote_amount: f64,
    /// Quote amount in USD at trade time, when the SOL price for that day is known.
    pub usd: Option<f64>,
}

impl Trade {
    /// USD per token at the leader's fill.
    pub fn price_usd(&self) -> Option<f64> {
        self.usd.filter(|_| self.token_amount > 0.0).map(|u| u / self.token_amount)
    }
}

/// A wallet's net balance change per mint in one transaction (SOL under WSOL, fee excluded).
pub struct TxDelta {
    pub signature: String,
    pub ts: DateTime<Utc>,
    pub deltas: HashMap<String, f64>,
}

/// Classifies a transaction as a swap: exactly one non-quote token moves one
/// way and SOL or a stablecoin moves the other. Anything else (transfers,
/// multi-token routes, LP actions) is not a trade.
pub fn classify(tx: &TxDelta) -> Option<Trade> {
    const DUST: f64 = 1e-9;
    let moved: Vec<(&String, f64)> = tx.deltas.iter().filter(|(_, d)| d.abs() > DUST).map(|(m, d)| (m, *d)).collect();
    let is_usd = |m: &str| m == USDC || m == USDT;
    let sol = tx.deltas.get(WSOL).copied().unwrap_or(0.0);
    let usd = tx.deltas.iter().filter(|(m, _)| is_usd(m)).map(|(_, d)| *d).sum::<f64>();
    let tokens: Vec<(&String, f64)> = moved.iter().filter(|(m, _)| m.as_str() != WSOL && !is_usd(m)).copied().collect();
    let [(mint, token_delta)] = tokens.as_slice() else { return None };

    // Prefer the stablecoin leg when both appear (SOL then is usually rent or fees).
    let (quote, quote_delta) = if usd.abs() > DUST { (Quote::USD, usd) } else { (Quote::SOL, sol) };
    if quote_delta.abs() <= DUST || quote_delta.signum() == token_delta.signum() {
        return None;
    }
    // Ignore SOL-quoted "swaps" whose SOL leg is only rent (< 0.0001 SOL).
    if quote == Quote::SOL && quote_delta.abs() < 1e-4 {
        return None;
    }
    Some(Trade {
        signature: tx.signature.clone(),
        ts: tx.ts,
        side: if *token_delta > 0.0 { Side::Buy } else { Side::Sell },
        mint: (*mint).clone(),
        token_amount: token_delta.abs(),
        quote,
        quote_amount: quote_delta.abs(),
        usd: None,
    })
}

// ---------------------------------------------------------------- history sources

pub struct Page {
    pub txs: Vec<TxDelta>,
    /// Signature to continue from (older), if there may be more.
    pub next_before: Option<String>,
}

pub enum HistorySource {
    /// `base` serves the Enhanced Transactions API; `rpc` is Helius's JSON-RPC endpoint.
    Helius { base: String, key: String, rpc: String },
    Rpc { url: String },
}

/// Requests made to the history source since start, for the admin page's cost view.
/// Helius bills the Enhanced Transactions API at ~100 credits a call and plain RPC at ~1.
pub static ENHANCED_CALLS: AtomicU64 = AtomicU64::new(0);
pub static RPC_CALLS: AtomicU64 = AtomicU64::new(0);

/// Jupiter's v6 aggregator: most Solana swaps route through it.
pub const JUPITER_V6: &str = "JUP6LkbZbjS1jKKwapdHNy74zcZ3tLUZoi5QNyVTaV4";

impl HistorySource {
    pub fn from_env() -> Self {
        match std::env::var("HELIUS_API_KEY").ok().filter(|k| !k.trim().is_empty()) {
            Some(key) => HistorySource::Helius {
                base: std::env::var("HELIUS_API_URL").unwrap_or_else(|_| "https://api-mainnet.helius-rpc.com".into()).trim_end_matches('/').to_string(),
                rpc: std::env::var("HELIUS_RPC_URL").unwrap_or_else(|_| format!("https://mainnet.helius-rpc.com/?api-key={key}")),
                key,
            },
            // Leaders trade on mainnet, whatever cluster the vaults use.
            None => HistorySource::Rpc { url: std::env::var("HISTORY_RPC_URL").unwrap_or_else(|_| "https://api.mainnet-beta.solana.com".into()) },
        }
    }

    /// Mainnet JSON-RPC, for facts about mainnet tokens (decimals, token program).
    pub fn rpc_url(&self) -> &str {
        match self { HistorySource::Helius { rpc, .. } => rpc, HistorySource::Rpc { url } => url }
    }

    pub fn name(&self) -> &'static str {
        match self { HistorySource::Helius { .. } => "helius", HistorySource::Rpc { .. } => "rpc" }
    }

    /// Newest-first page of swap transactions, optionally older than `before`
    /// and no older than `since`.
    pub async fn page(&self, http: &reqwest::Client, wallet: &str, before: Option<&str>, since: Option<DateTime<Utc>>) -> Result<Page> {
        match self {
            HistorySource::Helius { base, key, .. } => helius_page(http, base, key, wallet, before, since).await,
            HistorySource::Rpc { url } => rpc_page(http, url, wallet, before, since).await,
        }
    }

    /// Newest signature of any kind for an address: a cheap "anything new?" check.
    pub async fn latest_signature(&self, http: &reqwest::Client, address: &str) -> Result<Option<String>> {
        let url = match self { HistorySource::Helius { rpc, .. } => rpc, HistorySource::Rpc { url } => url };
        let v = rpc_call(http, url, "getSignaturesForAddress", serde_json::json!([address, { "limit": 1 }])).await?;
        Ok(v.as_array().and_then(|a| a.first()).and_then(|s| s["signature"].as_str()).map(str::to_string))
    }

    /// The newest swaps through a program, each with its trader (the fee payer).
    /// Helius returns up to 100 parsed swaps in one call; plain RPC samples `rpc_sample`.
    pub async fn program_swaps(&self, http: &reqwest::Client, program: &str, rpc_sample: usize) -> Result<(usize, Vec<(String, TxDelta)>)> {
        match self {
            // Listing a program this busy with a type filter times out, so: the newest 100
            // signatures over RPC (~1 credit), then one batch parse (~100 credits).
            HistorySource::Helius { base, key, rpc } => {
                let sigs = rpc_call(http, rpc, "getSignaturesForAddress", serde_json::json!([program, { "limit": 100 }])).await
                    .context("helius program signatures")?;
                let sigs: Vec<String> = sigs.as_array().into_iter().flatten()
                    .filter(|s| s["err"].is_null())
                    .filter_map(|s| s["signature"].as_str().map(str::to_string))
                    .collect();
                if sigs.is_empty() {
                    return Ok((0, vec![]));
                }
                let parsed = helius_parse(http, base, key, &sigs).await.context("helius parse")?;
                let out = parsed.iter().filter_map(|t| {
                    let trader = t["feePayer"].as_str()?.to_string();
                    helius_delta(t, &trader).map(|d| (trader, d))
                }).collect();
                Ok((parsed.len(), out))
            }
            HistorySource::Rpc { url } => {
                let sigs = rpc_call(http, url, "getSignaturesForAddress", serde_json::json!([program, { "limit": rpc_sample }])).await?;
                let sigs = sigs.as_array().cloned().unwrap_or_default();
                let mut out = Vec::new();
                for s in sigs.iter().filter(|s| s["err"].is_null()) {
                    let Some(sig) = s["signature"].as_str() else { continue };
                    let tx = rpc_call(http, url, "getTransaction", serde_json::json!([sig, { "encoding": "jsonParsed", "maxSupportedTransactionVersion": 0 }])).await?;
                    let keys = &tx["transaction"]["message"]["accountKeys"];
                    let Some(trader) = keys[0]["pubkey"].as_str().or(keys[0].as_str()).map(str::to_string) else { continue };
                    if let Some(d) = rpc_delta(&tx, sig, &trader) { out.push((trader, d)); }
                }
                Ok((sigs.len(), out))
            }
        }
    }

    /// Whether the wallet has any transaction at or before `at` (proves its age).
    pub async fn active_before(&self, http: &reqwest::Client, wallet: &str, at: DateTime<Utc>) -> Result<bool> {
        match self {
            HistorySource::Helius { base, key, .. } => {
                let url = format!("{base}/v0/addresses/{wallet}/transactions?api-key={key}&limit=1&lte-time={}", at.timestamp());
                let v: Value = get_json(http, &url).await?;
                Ok(v.as_array().is_some_and(|a| !a.is_empty()))
            }
            // Plain RPC cannot search by time; the caller falls back to the oldest fetched signature.
            HistorySource::Rpc { .. } => Err(anyhow!("age probes need HELIUS_API_KEY")),
        }
    }
}

/// Drops the URL from a request error: Helius URLs carry the API key, and these
/// errors reach logs, the database and the admin page.
fn redact(e: reqwest::Error) -> anyhow::Error {
    anyhow!(e.without_url())
}

async fn get_json(http: &reqwest::Client, url: &str) -> Result<Value> {
    if url.contains("/v0/") {
        ENHANCED_CALLS.fetch_add(1, Ordering::Relaxed);
    }
    let mut wait = 500;
    for attempt in 0..5 {
        let res = http.get(url).timeout(Duration::from_secs(30)).send().await.map_err(redact)?;
        if res.status().as_u16() == 429 && attempt < 4 {
            tokio::time::sleep(Duration::from_millis(wait)).await;
            wait *= 2;
            continue;
        }
        return res.error_for_status().map_err(redact)?.json().await.map_err(redact);
    }
    unreachable!()
}

/// Helius parses up to 100 transactions by signature in one call.
async fn helius_parse(http: &reqwest::Client, base: &str, key: &str, signatures: &[String]) -> Result<Vec<Value>> {
    ENHANCED_CALLS.fetch_add(1, Ordering::Relaxed);
    let res = http
        .post(format!("{base}/v0/transactions?api-key={key}"))
        .json(&serde_json::json!({ "transactions": signatures }))
        .timeout(Duration::from_secs(30))
        .send().await.map_err(redact)?;
    let v: Value = res.error_for_status().map_err(redact)?.json().await.map_err(redact)?;
    Ok(v.as_array().cloned().unwrap_or_default())
}

async fn helius_page(http: &reqwest::Client, base: &str, key: &str, wallet: &str, before: Option<&str>, since: Option<DateTime<Utc>>) -> Result<Page> {
    let mut url = format!("{base}/v0/addresses/{wallet}/transactions?api-key={key}&type=SWAP&limit=100");
    if let Some(b) = before { url.push_str(&format!("&before-signature={b}")); }
    if let Some(s) = since { url.push_str(&format!("&gte-time={}", s.timestamp())); }
    let v = get_json(http, &url).await.context("helius history")?;
    let arr = v.as_array().cloned().unwrap_or_default();
    let next_before = if arr.len() == 100 { arr.last().and_then(|t| t["signature"].as_str()).map(str::to_string) } else { None };
    let txs = arr.iter().filter_map(|t| helius_delta(t, wallet)).collect();
    Ok(Page { txs, next_before })
}

/// Net change for `wallet` from Helius's per-account balance changes.
fn helius_delta(tx: &Value, wallet: &str) -> Option<TxDelta> {
    let signature = tx["signature"].as_str()?.to_string();
    let ts = DateTime::from_timestamp(tx["timestamp"].as_i64()?, 0)?;
    let mut deltas: HashMap<String, f64> = HashMap::new();
    for acc in tx["accountData"].as_array()? {
        if acc["account"].as_str() == Some(wallet) {
            let mut lamports = acc["nativeBalanceChange"].as_i64().unwrap_or(0);
            if tx["feePayer"].as_str() == Some(wallet) {
                lamports += tx["fee"].as_i64().unwrap_or(0);
            }
            *deltas.entry(WSOL.into()).or_default() += lamports as f64 / 1e9;
        }
        for change in acc["tokenBalanceChanges"].as_array().into_iter().flatten() {
            if change["userAccount"].as_str() != Some(wallet) { continue; }
            let raw = &change["rawTokenAmount"];
            let amount: f64 = raw["tokenAmount"].as_str().and_then(|s| s.parse().ok()).or_else(|| raw["tokenAmount"].as_f64())?;
            let decimals = raw["decimals"].as_i64().unwrap_or(0) as i32;
            *deltas.entry(change["mint"].as_str()?.to_string()).or_default() += amount / 10f64.powi(decimals);
        }
    }
    Some(TxDelta { signature, ts, deltas })
}

async fn rpc_call(http: &reqwest::Client, url: &str, method: &str, params: Value) -> Result<Value> {
    RPC_CALLS.fetch_add(1, Ordering::Relaxed);
    let body = serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
    let mut wait = 500;
    for attempt in 0..5 {
        let res = http.post(url).json(&body).timeout(Duration::from_secs(30)).send().await.map_err(redact)?;
        if res.status().as_u16() == 429 && attempt < 4 {
            tokio::time::sleep(Duration::from_millis(wait)).await;
            wait *= 2;
            continue;
        }
        let v: Value = res.error_for_status().map_err(redact)?.json().await.map_err(redact)?;
        if let Some(e) = v.get("error") { return Err(anyhow!("{method}: {e}")); }
        return Ok(v["result"].clone());
    }
    unreachable!()
}

async fn rpc_page(http: &reqwest::Client, url: &str, wallet: &str, before: Option<&str>, since: Option<DateTime<Utc>>) -> Result<Page> {
    let mut opts = serde_json::json!({ "limit": 100 });
    if let Some(b) = before { opts["before"] = b.into(); }
    let sigs = rpc_call(http, url, "getSignaturesForAddress", serde_json::json!([wallet, opts])).await?;
    let sigs = sigs.as_array().cloned().unwrap_or_default();
    let mut txs = Vec::new();
    let mut reached_since = false;
    for s in &sigs {
        if !s["err"].is_null() { continue; }
        let Some(sig) = s["signature"].as_str() else { continue };
        if let (Some(since), Some(bt)) = (since, s["blockTime"].as_i64()) {
            if bt < since.timestamp() { reached_since = true; break; }
        }
        let tx = rpc_call(http, url, "getTransaction", serde_json::json!([sig, { "encoding": "jsonParsed", "maxSupportedTransactionVersion": 0 }])).await?;
        if let Some(d) = rpc_delta(&tx, sig, wallet) { txs.push(d); }
    }
    let next_before = if sigs.len() == 100 && !reached_since { sigs.last().and_then(|s| s["signature"].as_str()).map(str::to_string) } else { None };
    Ok(Page { txs, next_before })
}

/// Net change for `wallet` from a jsonParsed transaction's pre/post balances.
fn rpc_delta(tx: &Value, sig: &str, wallet: &str) -> Option<TxDelta> {
    let ts = DateTime::from_timestamp(tx["blockTime"].as_i64()?, 0)?;
    let meta = &tx["meta"];
    let keys = tx["transaction"]["message"]["accountKeys"].as_array()?;
    let idx = keys.iter().position(|k| k["pubkey"].as_str() == Some(wallet) || k.as_str() == Some(wallet))?;
    let mut deltas: HashMap<String, f64> = HashMap::new();
    let pre = meta["preBalances"][idx].as_i64()?;
    let post = meta["postBalances"][idx].as_i64()?;
    let fee = if idx == 0 { meta["fee"].as_i64().unwrap_or(0) } else { 0 };
    *deltas.entry(WSOL.into()).or_default() += (post - pre + fee) as f64 / 1e9;
    let sum = |list: &Value, sign: f64, deltas: &mut HashMap<String, f64>| {
        for b in list.as_array().into_iter().flatten() {
            if b["owner"].as_str() != Some(wallet) { continue; }
            let (Some(mint), Some(amount)) = (b["mint"].as_str(), b["uiTokenAmount"]["uiAmountString"].as_str().and_then(|s| s.parse::<f64>().ok())) else { continue };
            *deltas.entry(mint.to_string()).or_default() += sign * amount;
        }
    };
    sum(&meta["preTokenBalances"], -1.0, &mut deltas);
    sum(&meta["postTokenBalances"], 1.0, &mut deltas);
    Some(TxDelta { signature: sig.to_string(), ts, deltas })
}

// ---------------------------------------------------------------- prices

/// Daily SOL/USD closes (CoinGecko). Free tier serves up to 365 days.
pub async fn fetch_sol_daily(http: &reqwest::Client, days: u32) -> Result<Vec<(NaiveDate, f64)>> {
    let base = std::env::var("COINGECKO_API_URL").unwrap_or_else(|_| "https://api.coingecko.com".into());
    let url = format!("{base}/api/v3/coins/solana/market_chart?vs_currency=usd&days={days}&interval=daily");
    let v: Value = http
        .get(url)
        .header("user-agent", "tallyhand-agent-server/0.1")
        .header("accept", "application/json")
        .timeout(Duration::from_secs(20))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let mut out = Vec::new();
    for p in v["prices"].as_array().ok_or_else(|| anyhow!("no prices"))? {
        let (Some(ms), Some(usd)) = (p[0].as_f64(), p[1].as_f64()) else { continue };
        if let Some(d) = DateTime::from_timestamp_millis(ms as i64) {
            out.push((d.date_naive(), usd));
        }
    }
    Ok(out)
}

/// A mainnet token's decimals and owning token program (SPL Token or Token-2022).
#[derive(Debug, Clone, Copy)]
pub struct MintInfo {
    pub decimals: u8,
    pub token_program: solana_sdk::pubkey::Pubkey,
}

/// Looks a mainnet mint up once and remembers it: neither field ever changes.
pub async fn mint_info(http: &reqwest::Client, rpc_url: &str, mint: &str) -> Result<MintInfo> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<HashMap<String, MintInfo>>> = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(m) = cache.lock().unwrap().get(mint) {
        return Ok(*m);
    }
    let v = rpc_call(http, rpc_url, "getAccountInfo", serde_json::json!([mint, { "encoding": "jsonParsed" }])).await?;
    let value = &v["value"];
    let decimals = value["data"]["parsed"]["info"]["decimals"].as_u64().ok_or_else(|| anyhow!("{mint} is not a token mint"))? as u8;
    let token_program = value["owner"].as_str().and_then(|o| o.parse().ok()).ok_or_else(|| anyhow!("{mint}: no owner"))?;
    let info = MintInfo { decimals, token_program };
    cache.lock().unwrap().insert(mint.to_string(), info);
    Ok(info)
}

pub fn jup_base() -> String {
    std::env::var("JUPITER_API_URL").unwrap_or_else(|_| "https://lite-api.jup.ag".into()).trim_end_matches('/').to_string()
}

/// Current USD prices for up to 50 mints per request; missing mints are absent.
pub async fn current_prices(http: &reqwest::Client, mints: &[String]) -> HashMap<String, f64> {
    let mut out = HashMap::new();
    for chunk in mints.chunks(50) {
        let url = format!("{}/price/v3?ids={}", jup_base(), chunk.join(","));
        let Ok(v) = get_json(http, &url).await else { continue };
        for m in chunk {
            if let Some(p) = v[m]["usdPrice"].as_f64() { out.insert(m.clone(), p); }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tx(d: &[(&str, f64)]) -> TxDelta {
        TxDelta { signature: "s".into(), ts: Utc::now(), deltas: d.iter().map(|(m, v)| (m.to_string(), *v)).collect() }
    }

    #[test]
    fn classifies_sol_buy_and_usd_sell() {
        let t = classify(&tx(&[(WSOL, -1.5), ("BONK", 1000.0)])).unwrap();
        assert_eq!((t.side, t.quote, t.quote_amount, t.token_amount), (Side::Buy, Quote::SOL, 1.5, 1000.0));
        let t = classify(&tx(&[(USDC, 120.0), ("BONK", -500.0), (WSOL, -0.002)])).unwrap();
        assert_eq!((t.side, t.quote, t.quote_amount), (Side::Sell, Quote::USD, 120.0));
    }

    #[test]
    fn rejects_transfers_routes_and_rent_only_legs() {
        assert!(classify(&tx(&[("BONK", 1000.0)])).is_none(), "plain receive");
        assert!(classify(&tx(&[(WSOL, -1.0), ("A", 5.0), ("B", 5.0)])).is_none(), "two tokens");
        assert!(classify(&tx(&[(WSOL, 1.0), ("A", 5.0)])).is_none(), "both legs inflow");
        assert!(classify(&tx(&[(WSOL, -0.00002), ("A", 5.0)])).is_none(), "rent-sized SOL leg");
    }

    #[test]
    fn helius_delta_excludes_fee_and_other_accounts() {
        let v = serde_json::json!({
            "signature": "sig", "timestamp": 1_700_000_000, "fee": 5000, "feePayer": "W",
            "accountData": [
                { "account": "W", "nativeBalanceChange": -1_000_005_000i64, "tokenBalanceChanges": [] },
                { "account": "ata", "nativeBalanceChange": 0, "tokenBalanceChanges": [
                    { "userAccount": "W", "mint": "BONK", "rawTokenAmount": { "tokenAmount": "250000", "decimals": 2 } },
                    { "userAccount": "POOL", "mint": "BONK", "rawTokenAmount": { "tokenAmount": "-250000", "decimals": 2 } }
                ] }
            ]
        });
        let d = helius_delta(&v, "W").unwrap();
        let t = classify(&d).unwrap();
        assert_eq!((t.side, t.token_amount, t.quote_amount), (Side::Buy, 2500.0, 1.0));
    }

    #[test]
    fn rpc_delta_reads_parsed_balances_and_excludes_the_fee() {
        // Shape of getTransaction(jsonParsed, maxSupportedTransactionVersion 0).
        let v = serde_json::json!({
            "blockTime": 1_700_000_000,
            "meta": {
                "fee": 5000,
                "preBalances": [2_000_005_000u64, 0], "postBalances": [1_500_000_000u64, 0],
                "preTokenBalances": [
                    { "accountIndex": 3, "mint": USDC, "owner": "POOL", "uiTokenAmount": { "uiAmountString": "1000" } }
                ],
                "postTokenBalances": [
                    { "accountIndex": 2, "mint": "WIF", "owner": "W", "uiTokenAmount": { "uiAmountString": "42.5" } },
                    { "accountIndex": 3, "mint": USDC, "owner": "POOL", "uiTokenAmount": { "uiAmountString": "1000" } }
                ]
            },
            "transaction": { "message": { "accountKeys": [
                { "pubkey": "W", "signer": true }, { "pubkey": "POOL" }
            ] } }
        });
        let d = rpc_delta(&v, "sig", "W").unwrap();
        let t = classify(&d).unwrap();
        assert_eq!((t.side, t.mint.as_str(), t.token_amount, t.quote), (Side::Buy, "WIF", 42.5, Quote::SOL));
        assert!((t.quote_amount - 0.5).abs() < 1e-12, "fee excluded: {}", t.quote_amount);
    }
}
