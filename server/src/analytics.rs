//! Wallet performance over a window, computed from the wallet's own swaps.
//!
//! - Average-cost basis per token, built from the wallet's whole history.
//! - At the window start, held positions are re-based to their last traded
//!   price, so gains made before the window are not counted in it.
//! - Conservative: a sell of tokens with no recorded buy (airdrops, transfers
//!   in) earns no profit, and open positions with no current price are marked
//!   at zero.

use crate::market::{Side, Trade};
use chrono::{DateTime, Duration, Utc};
use std::collections::HashMap;

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct WindowStats {
    pub window_days: i32,
    pub full_history: bool,
    /// Days of data actually behind the numbers.
    pub span_days: f64,
    pub pnl_usd: f64,
    pub realized_usd: f64,
    pub unrealized_usd: f64,
    pub volume_usd: f64,
    /// PnL over the peak capital the wallet had at work in the window.
    pub roi: Option<f64>,
    pub trades: i32,
    pub closed: i32,
    pub win_rate: Option<f64>,
    pub max_drawdown_usd: f64,
    pub profit_factor: Option<f64>,
}

#[derive(Default, Clone, Copy)]
struct Position {
    amount: f64,
    cost: f64,
}

/// Coverage facts about a wallet's history.
#[derive(Clone, Copy)]
pub struct Coverage {
    /// Oldest activity we can prove.
    pub known_since: Option<DateTime<Utc>>,
    /// We hold every swap after this time.
    pub covered_from: Option<DateTime<Utc>>,
}

impl Coverage {
    /// True when the wallet is at least as old as the window and our data spans it.
    pub fn covers(&self, start: DateTime<Utc>) -> bool {
        self.known_since.is_some_and(|k| k <= start) && self.covered_from.is_some_and(|c| c <= start)
    }
}

/// `trades` sorted oldest first. `marks` are current USD prices by mint.
pub fn window_stats(trades: &[Trade], window_days: i32, now: DateTime<Utc>, coverage: Coverage, marks: &HashMap<String, f64>) -> WindowStats {
    let start = now - Duration::days(window_days as i64);
    let full = coverage.covers(start);
    let data_from = coverage.covered_from.map_or(start, |c| c.max(start));
    let mut s = WindowStats { window_days, full_history: full, span_days: ((now - data_from).num_seconds().max(0) as f64) / 86400.0, ..Default::default() };

    let mut pos: HashMap<&str, Position> = HashMap::new();
    let mut last_price: HashMap<&str, f64> = HashMap::new();
    let mut rebased = false;
    let (mut cum, mut peak, mut gross_win, mut gross_loss, mut wins) = (0.0f64, 0.0f64, 0.0f64, 0.0f64, 0);
    let mut deployed_peak = 0.0f64;

    for t in trades.iter().filter(|t| t.ts <= now) {
        let Some(usd) = t.usd else { continue };
        if !rebased && t.ts >= start {
            rebase(&mut pos, &last_price);
            rebased = true;
        }
        let in_window = t.ts >= start;
        let p = pos.entry(t.mint.as_str()).or_default();
        last_price.insert(t.mint.as_str(), usd / t.token_amount);
        match t.side {
            Side::Buy => {
                p.amount += t.token_amount;
                p.cost += usd;
            }
            Side::Sell => {
                let sold = t.token_amount.min(p.amount);
                if sold > 0.0 {
                    let basis = p.cost * sold / p.amount;
                    let proceeds = usd * sold / t.token_amount;
                    p.amount -= sold;
                    p.cost -= basis;
                    if p.amount < 1e-12 { *p = Position::default(); }
                    if in_window {
                        let pnl = proceeds - basis;
                        s.realized_usd += pnl;
                        s.closed += 1;
                        if pnl > 0.0 { wins += 1; gross_win += pnl } else { gross_loss -= pnl }
                        cum += pnl;
                        peak = peak.max(cum);
                        s.max_drawdown_usd = s.max_drawdown_usd.max(peak - cum);
                    }
                }
            }
        }
        if in_window {
            s.trades += 1;
            s.volume_usd += usd;
            deployed_peak = deployed_peak.max(pos.values().map(|p| p.cost).sum());
        }
    }
    if !rebased {
        rebase(&mut pos, &last_price);
    }
    s.unrealized_usd = pos.iter().map(|(m, p)| p.amount * marks.get(*m).copied().unwrap_or(0.0) - p.cost).sum();
    s.pnl_usd = s.realized_usd + s.unrealized_usd;
    let final_cum = cum + s.unrealized_usd;
    s.max_drawdown_usd = s.max_drawdown_usd.max(peak - final_cum);
    s.roi = (deployed_peak > 0.0).then(|| s.pnl_usd / deployed_peak);
    s.win_rate = (s.closed > 0).then(|| wins as f64 / s.closed as f64);
    s.profit_factor = (gross_loss > 0.0).then(|| gross_win / gross_loss).or((gross_win > 0.0).then_some(f64::INFINITY));
    if s.profit_factor.is_some_and(|p| p.is_infinite()) { s.profit_factor = Some(999.0); }
    s
}

/// Positions held into the window are valued at their last traded price.
fn rebase(pos: &mut HashMap<&str, Position>, last_price: &HashMap<&str, f64>) {
    for (mint, p) in pos.iter_mut() {
        if p.amount > 0.0 {
            p.cost = p.amount * last_price.get(mint).copied().unwrap_or(p.cost / p.amount);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::market::Quote;

    fn t(days_ago: i64, side: Side, mint: &str, tokens: f64, usd: f64, now: DateTime<Utc>) -> Trade {
        Trade { signature: format!("{days_ago}{mint}{tokens}"), ts: now - Duration::days(days_ago), side, mint: mint.into(), token_amount: tokens, quote: Quote::USD, quote_amount: usd, usd: Some(usd) }
    }
    fn cov(now: DateTime<Utc>, days: i64) -> Coverage {
        Coverage { known_since: Some(now - Duration::days(days)), covered_from: Some(now - Duration::days(days)) }
    }

    #[test]
    fn realized_profit_win_rate_and_drawdown() {
        let now = Utc::now();
        let trades = vec![
            t(50, Side::Buy, "A", 100.0, 100.0, now),
            t(40, Side::Sell, "A", 100.0, 150.0, now), // +50
            t(30, Side::Buy, "B", 10.0, 100.0, now),
            t(20, Side::Sell, "B", 10.0, 70.0, now),  // -30
        ];
        let s = window_stats(&trades, 90, now, cov(now, 400), &HashMap::new());
        assert!((s.realized_usd - 20.0).abs() < 1e-9);
        assert_eq!((s.closed, s.trades), (2, 4));
        assert_eq!(s.win_rate, Some(0.5));
        assert!((s.max_drawdown_usd - 30.0).abs() < 1e-9);
        assert!((s.profit_factor.unwrap() - 50.0 / 30.0).abs() < 1e-9);
        assert!(s.full_history);
    }

    #[test]
    fn gains_before_the_window_are_not_counted() {
        let now = Utc::now();
        // Bought at 1, traded at 3 before the window, sold at 4 inside it: only 3→4 counts.
        let trades = vec![
            t(200, Side::Buy, "A", 100.0, 100.0, now),
            t(120, Side::Buy, "A", 1.0, 3.0, now),
            t(10, Side::Sell, "A", 101.0, 404.0, now),
        ];
        let s = window_stats(&trades, 90, now, cov(now, 400), &HashMap::new());
        assert!((s.realized_usd - 101.0).abs() < 1e-9, "{}", s.realized_usd);
    }

    #[test]
    fn unknown_basis_earns_nothing_and_missing_marks_are_zero() {
        let now = Utc::now();
        let trades = vec![
            t(10, Side::Sell, "AIRDROP", 1000.0, 500.0, now),
            t(5, Side::Buy, "DEAD", 10.0, 50.0, now),
        ];
        let s = window_stats(&trades, 90, now, cov(now, 400), &HashMap::new());
        assert_eq!(s.realized_usd, 0.0);
        assert_eq!(s.unrealized_usd, -50.0);
        let marks = HashMap::from([("DEAD".to_string(), 8.0)]);
        assert_eq!(window_stats(&trades, 90, now, cov(now, 400), &marks).unrealized_usd, 30.0);
    }

    #[test]
    fn young_wallets_are_not_full_history() {
        let now = Utc::now();
        let trades = vec![t(100, Side::Buy, "A", 1.0, 1.0, now)];
        let s = window_stats(&trades, 180, now, cov(now, 120), &HashMap::new());
        assert!(!s.full_history);
        assert!((s.span_days - 120.0).abs() < 0.01);
        assert!(window_stats(&trades, 90, now, cov(now, 120), &HashMap::new()).full_history);
    }
}
