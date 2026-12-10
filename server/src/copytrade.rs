//! Copy-trading rules and the book they act on. The same `Book` and `decide`
//! drive the backtester and the live paper trader, so a backtest exercises the
//! code that runs live.
//!
//! Ideas borrowed from operator copy bots: per-leader budgets ("lanes"), copy
//! sizing as a fixed amount or a percentage of the leader's trade, a per-trade
//! cap, separate buy/sell slippage, proportional sells or flatten-on-first-sell,
//! and optional compounding.

use crate::market::Side;
use crate::strategy::{BookView, Decision, ScriptStrategy, SignalView, Strategy};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RankBy {
    Pnl,
    Roi,
    WinRate,
    ProfitFactor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Weighting {
    Equal,
    /// Best-ranked leader gets the most: weights n, n-1, … 1.
    ByRank,
    Custom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SizingMode {
    /// Copy every qualifying trade with this many USD.
    FixedUsd,
    /// Copy this percentage of the leader's trade size.
    PctOfLeader,
    /// Spend this percentage of the leader's lane budget.
    PctOfLane,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SellPolicy {
    /// Sell the same share of our position as the leader sold of theirs.
    Proportional,
    /// Sell everything on the leader's first sell.
    Flatten,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeaderPick {
    pub wallet: String,
    /// Relative weight; normalized across leaders.
    pub weight: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CopyConfig {
    // What counts as strong performance
    pub window_days: i32,
    pub require_full_history: bool,
    pub rank_by: RankBy,
    pub min_trades: i32,
    pub min_win_rate: f64,
    /// Whom to copy
    pub max_leaders: usize,
    pub weighting: Weighting,
    pub leaders: Vec<LeaderPick>,
    // Which trades to copy and how big
    pub min_leader_trade_usd: f64,
    pub sizing: SizingMode,
    pub sizing_value: f64,
    pub max_trade_usd: f64,
    pub max_position_pct: f64,
    pub sell_policy: SellPolicy,
    pub slippage_bps_buy: u32,
    pub slippage_bps_sell: u32,
    pub fee_bps: u32,
    pub compound: bool,
    pub starting_usd: f64,
    // Custom code
    pub strategy: String,
    pub script: Option<String>,
}

impl Default for CopyConfig {
    fn default() -> Self {
        Self {
            window_days: 180,
            require_full_history: true,
            rank_by: RankBy::Pnl,
            min_trades: 20,
            min_win_rate: 0.0,
            max_leaders: 3,
            weighting: Weighting::Equal,
            leaders: vec![],
            min_leader_trade_usd: 100.0,
            sizing: SizingMode::FixedUsd,
            sizing_value: 25.0,
            max_trade_usd: 50.0,
            max_position_pct: 25.0,
            sell_policy: SellPolicy::Proportional,
            slippage_bps_buy: 150,
            slippage_bps_sell: 250,
            fee_bps: 30,
            compound: false,
            starting_usd: 1000.0,
            strategy: "default".into(),
            script: None,
        }
    }
}

/// Starting points for beginners: (id, title, explanation, config).
pub fn presets() -> Vec<(&'static str, &'static str, &'static str, CopyConfig)> {
    let base = CopyConfig::default();
    vec![
        ("conservative", "Conservative", "Five proven wallets with a full year of history, small fixed trades, and only their bigger trades copied.", CopyConfig {
            window_days: 365, require_full_history: true, rank_by: RankBy::ProfitFactor, min_trades: 50, min_win_rate: 0.5,
            max_leaders: 5, min_leader_trade_usd: 500.0, sizing: SizingMode::FixedUsd, sizing_value: 10.0, max_trade_usd: 20.0,
            max_position_pct: 10.0, sell_policy: SellPolicy::Flatten, ..base.clone()
        }),
        ("balanced", "Balanced", "Three wallets ranked by 6-month PnL with full history, copying 2% of each leader's trade, capped at $50.", CopyConfig {
            sizing: SizingMode::PctOfLeader, sizing_value: 2.0, ..base.clone()
        }),
        ("aggressive", "Aggressive", "The two best 3-month wallets, weighted by rank, larger trades, and profits reinvested.", CopyConfig {
            window_days: 90, require_full_history: false, min_trades: 10, max_leaders: 2, weighting: Weighting::ByRank,
            min_leader_trade_usd: 50.0, sizing: SizingMode::PctOfLane, sizing_value: 10.0, max_trade_usd: 150.0,
            max_position_pct: 40.0, compound: true, ..base
        }),
    ]
}

impl CopyConfig {
    pub fn validate(&self) -> Result<(), String> {
        let check = |ok: bool, msg: &str| if ok { Ok(()) } else { Err(msg.to_string()) };
        check([90, 180, 365].contains(&self.window_days), "window must be 90, 180 or 365 days")?;
        check((1..=10).contains(&self.max_leaders), "copy between 1 and 10 leaders")?;
        check(self.leaders.len() <= self.max_leaders, "more leaders picked than the maximum")?;
        check(self.leaders.iter().all(|l| l.weight > 0.0 && l.weight.is_finite()), "leader weights must be positive")?;
        check(self.min_leader_trade_usd >= 0.0, "minimum leader trade cannot be negative")?;
        check(self.sizing_value > 0.0, "trade size must be positive")?;
        check(self.sizing != SizingMode::PctOfLeader || self.sizing_value <= 100.0, "copy at most 100% of a leader's trade")?;
        check(self.sizing != SizingMode::PctOfLane || self.sizing_value <= 100.0, "spend at most 100% of a lane per trade")?;
        check(self.max_trade_usd >= 1.0, "maximum trade must be at least $1")?;
        check(self.max_position_pct > 0.0 && self.max_position_pct <= 100.0, "position limit must be 1–100% of a lane")?;
        check(self.slippage_bps_buy <= 5_000 && self.slippage_bps_sell <= 5_000, "slippage above 50% is not allowed")?;
        check(self.fee_bps <= 1_000, "fees above 10% are not allowed")?;
        check(self.starting_usd >= 10.0 && self.starting_usd <= 10_000_000.0, "starting balance must be $10 to $10M")?;
        check((0.0..=1.0).contains(&self.min_win_rate), "win rate is between 0 and 1")?;
        match self.strategy.as_str() {
            "script" => {
                let src = self.script.as_deref().ok_or("add a script or choose another strategy")?;
                ScriptStrategy::compile(src)?;
            }
            name => check(crate::strategy::builtin(name).is_some(), "unknown strategy")?,
        }
        Ok(())
    }

    pub fn build_strategy(&self) -> Box<dyn Strategy> {
        match self.strategy.as_str() {
            "script" => match self.script.as_deref().map(ScriptStrategy::compile) {
                Some(Ok(s)) => Box::new(s),
                _ => Box::new(crate::strategy::DefaultCopy),
            },
            name => crate::strategy::builtin(name).unwrap_or(Box::new(crate::strategy::DefaultCopy)),
        }
    }

    /// Normalized weights for `wallets` in rank order.
    pub fn weights_for(&self, wallets: &[String]) -> Vec<(String, f64)> {
        let n = wallets.len();
        let raw: Vec<f64> = wallets
            .iter()
            .enumerate()
            .map(|(i, w)| match self.weighting {
                Weighting::Equal => 1.0,
                Weighting::ByRank => (n - i) as f64,
                Weighting::Custom => self.leaders.iter().find(|l| &l.wallet == w).map_or(1.0, |l| l.weight),
            })
            .collect();
        let sum: f64 = raw.iter().sum();
        wallets.iter().cloned().zip(raw.into_iter().map(|r| r / sum)).collect()
    }
}

// ---------------------------------------------------------------- the book

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Position {
    pub amount: f64,
    pub cost: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Lane {
    pub weight: f64,
    pub budget: f64,
    pub cash: f64,
    pub positions: HashMap<String, Position>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Book {
    pub lanes: HashMap<String, Lane>,
    /// Profits set aside when compounding is off.
    pub reserve: f64,
    pub fees: f64,
}

/// A fill applied to the book.
#[derive(Debug, Clone, Serialize)]
pub struct Fill {
    pub side: Side,
    pub leader: String,
    pub mint: String,
    pub token_amount: f64,
    pub usd: f64,
    pub fee_usd: f64,
    pub price: f64,
    /// Realized PnL of a sell, against average cost.
    pub realized: Option<f64>,
}

impl Book {
    pub fn new(starting_usd: f64, weights: &[(String, f64)]) -> Self {
        let lanes = weights
            .iter()
            .map(|(w, f)| (w.clone(), Lane { weight: *f, budget: starting_usd * f, cash: starting_usd * f, positions: HashMap::new() }))
            .collect();
        Self { lanes, reserve: 0.0, fees: 0.0 }
    }

    pub fn cash(&self) -> f64 {
        self.lanes.values().map(|l| l.cash).sum::<f64>() + self.reserve
    }

    pub fn equity(&self, price: &dyn Fn(&str) -> Option<f64>) -> f64 {
        self.cash() + self.lanes.values().flat_map(|l| l.positions.iter()).map(|(m, p)| p.amount * price(m).unwrap_or(0.0)).sum::<f64>()
    }

    pub fn open_positions(&self) -> i64 {
        self.lanes.values().map(|l| l.positions.values().filter(|p| p.amount > 0.0).count() as i64).sum()
    }

    /// The default decision from the rules, then the strategy's say.
    pub fn decide(&self, cfg: &CopyConfig, strategy: &dyn Strategy, s: &SignalView, mark: &dyn Fn(&str) -> Option<f64>) -> Decision {
        let Some(lane) = self.lanes.get(&s.leader) else { return Decision::Skip { reason: "not a followed leader".into() } };
        let held = lane.positions.get(&s.mint).filter(|p| p.amount > 0.0);
        let book = BookView {
            equity_usd: self.equity(mark),
            cash_usd: self.cash(),
            lane_cash_usd: lane.cash,
            lane_budget_usd: lane.budget,
            position_usd: held.map_or(0.0, |p| p.cost),
            open_positions: self.open_positions(),
        };
        let default = match s.side {
            Side::Buy if s.leader_usd < cfg.min_leader_trade_usd => Decision::Skip { reason: format!("leader trade under ${}", cfg.min_leader_trade_usd) },
            Side::Buy => Decision::Buy {
                usd: match cfg.sizing {
                    SizingMode::FixedUsd => cfg.sizing_value,
                    SizingMode::PctOfLeader => s.leader_usd * cfg.sizing_value / 100.0,
                    SizingMode::PctOfLane => lane.budget * cfg.sizing_value / 100.0,
                },
            },
            // Exits follow the leader regardless of size, so we never get stuck holding.
            Side::Sell if held.is_none() => Decision::Skip { reason: "no position to sell".into() },
            Side::Sell => Decision::Sell { fraction: if cfg.sell_policy == SellPolicy::Flatten { 1.0 } else { s.leader_sell_fraction.clamp(0.0, 1.0) } },
        };
        if let Decision::Skip { .. } = default {
            if s.side == Side::Buy || held.is_none() {
                return default;
            }
        }
        // Hard limits apply after the strategy, which cannot exceed them.
        match strategy.on_signal(s, &book, default) {
            Decision::Buy { usd } => {
                let position_room = (lane.budget * cfg.max_position_pct / 100.0 - book.position_usd).max(0.0);
                let usd = usd.min(cfg.max_trade_usd).min(lane.cash).min(position_room);
                if usd < 1.0 {
                    let why = if lane.cash < 1.0 { "lane has no cash left" } else if position_room < 1.0 { "position limit reached" } else { "trade under $1" };
                    Decision::Skip { reason: why.into() }
                } else {
                    Decision::Buy { usd }
                }
            }
            Decision::Sell { fraction } if held.is_none() || fraction <= 0.0 => Decision::Skip { reason: "nothing to sell".into() },
            other => other,
        }
    }

    /// Applies a decision at `price` (USD per token, before slippage).
    pub fn apply(&mut self, cfg: &CopyConfig, leader: &str, mint: &str, d: &Decision, price: f64) -> Option<Fill> {
        if !(price.is_finite() && price > 0.0) {
            return None;
        }
        let fee_rate = cfg.fee_bps as f64 / 10_000.0;
        let lane = self.lanes.get_mut(leader)?;
        match *d {
            Decision::Buy { usd } => {
                let fill_price = price * (1.0 + cfg.slippage_bps_buy as f64 / 10_000.0);
                let fee = usd * fee_rate;
                let tokens = (usd - fee) / fill_price;
                lane.cash -= usd;
                let p = lane.positions.entry(mint.to_string()).or_default();
                p.amount += tokens;
                p.cost += usd;
                self.fees += fee;
                Some(Fill { side: Side::Buy, leader: leader.into(), mint: mint.into(), token_amount: tokens, usd, fee_usd: fee, price: fill_price, realized: None })
            }
            Decision::Sell { fraction } => {
                let p = lane.positions.get_mut(mint)?;
                let tokens = p.amount * fraction.clamp(0.0, 1.0);
                if tokens <= 0.0 {
                    return None;
                }
                let fill_price = price * (1.0 - cfg.slippage_bps_sell as f64 / 10_000.0);
                let gross = tokens * fill_price;
                let fee = gross * fee_rate;
                let basis = p.cost * tokens / p.amount;
                p.amount -= tokens;
                p.cost -= basis;
                if p.amount <= 1e-12 {
                    lane.positions.remove(mint);
                }
                lane.cash += gross - fee;
                if !cfg.compound && lane.cash > lane.budget {
                    self.reserve += lane.cash - lane.budget;
                    lane.cash = lane.budget;
                }
                self.fees += fee;
                Some(Fill { side: Side::Sell, leader: leader.into(), mint: mint.into(), token_amount: tokens, usd: gross - fee, fee_usd: fee, price: fill_price, realized: Some(gross - fee - basis) })
            }
            Decision::Skip { .. } => None,
        }
    }

    /// Records a fill whose amounts came from a real swap: `tokens` bought for
    /// `usd` spent, or sold for `usd` received, with `fee_usd` of that already
    /// counted in. Same accounting as `apply` (cost basis, realized PnL, reserve).
    #[allow(clippy::too_many_arguments)]
    pub fn apply_actual(&mut self, cfg: &CopyConfig, leader: &str, mint: &str, side: Side, tokens: f64, usd: f64, fee_usd: f64) -> Option<Fill> {
        if !(tokens > 0.0 && usd >= 0.0) {
            return None;
        }
        let lane = self.lanes.get_mut(leader)?;
        let price = usd / tokens;
        self.fees += fee_usd;
        match side {
            Side::Buy => {
                lane.cash -= usd;
                let p = lane.positions.entry(mint.to_string()).or_default();
                p.amount += tokens;
                p.cost += usd;
                Some(Fill { side, leader: leader.into(), mint: mint.into(), token_amount: tokens, usd, fee_usd, price, realized: None })
            }
            Side::Sell => {
                let p = lane.positions.get_mut(mint)?;
                let sold = tokens.min(p.amount);
                let basis = if p.amount > 0.0 { p.cost * sold / p.amount } else { 0.0 };
                p.amount -= sold;
                p.cost -= basis;
                if p.amount <= 1e-12 {
                    lane.positions.remove(mint);
                }
                lane.cash += usd;
                if !cfg.compound && lane.cash > lane.budget {
                    self.reserve += lane.cash - lane.budget;
                    lane.cash = lane.budget;
                }
                Some(Fill { side, leader: leader.into(), mint: mint.into(), token_amount: sold, usd, fee_usd, price, realized: Some(usd - basis) })
            }
        }
    }
}

/// Median of the leader's trade sizes, for scripts that size by conviction.
pub fn median(mut xs: Vec<f64>) -> f64 {
    if xs.is_empty() {
        return 0.0;
    }
    xs.sort_by(|a, b| a.total_cmp(b));
    xs[xs.len() / 2]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strategy::DefaultCopy;

    fn signal(side: Side, usd: f64, frac: f64) -> SignalView {
        SignalView { leader: "L".into(), side, mint: "M".into(), leader_usd: usd, leader_price: 1.0, leader_median_usd: usd, leader_sell_fraction: frac, leader_weight: 1.0, leader_pnl_usd: 0.0, leader_win_rate: 0.5, hour_utc: 0 }
    }
    fn no_marks(_: &str) -> Option<f64> { None }

    #[test]
    fn sizes_caps_and_round_trips_with_fees_and_slippage() {
        let cfg = CopyConfig { sizing: SizingMode::PctOfLeader, sizing_value: 10.0, max_trade_usd: 50.0, fee_bps: 100, slippage_bps_buy: 0, slippage_bps_sell: 0, ..Default::default() };
        let mut book = Book::new(1000.0, &[("L".into(), 1.0)]);
        // 10% of a $2000 leader trade = $200, capped at $50.
        let d = book.decide(&cfg, &DefaultCopy, &signal(Side::Buy, 2000.0, 1.0), &no_marks);
        assert_eq!(d, Decision::Buy { usd: 50.0 });
        book.apply(&cfg, "L", "M", &d, 1.0).unwrap();
        assert!((book.lanes["L"].positions["M"].amount - 49.5).abs() < 1e-9);
        // Leader sells half: we sell half, at a doubled price.
        let d = book.decide(&cfg, &DefaultCopy, &signal(Side::Sell, 10.0, 0.5), &no_marks);
        assert_eq!(d, Decision::Sell { fraction: 0.5 });
        let f = book.apply(&cfg, "L", "M", &d, 2.0).unwrap();
        assert!((f.usd - 24.75 * 2.0 * 0.99).abs() < 1e-9);
        assert!((f.realized.unwrap() - (49.005 - 25.0)).abs() < 1e-9);
    }

    #[test]
    fn small_leader_trades_and_unheld_sells_are_skipped() {
        let cfg = CopyConfig { min_leader_trade_usd: 100.0, ..Default::default() };
        let book = Book::new(1000.0, &[("L".into(), 1.0)]);
        assert!(matches!(book.decide(&cfg, &DefaultCopy, &signal(Side::Buy, 99.0, 1.0), &no_marks), Decision::Skip { .. }));
        assert!(matches!(book.decide(&cfg, &DefaultCopy, &signal(Side::Sell, 5000.0, 1.0), &no_marks), Decision::Skip { .. }));
    }

    #[test]
    fn position_limit_and_reserve_without_compounding() {
        let cfg = CopyConfig { sizing_value: 40.0, max_trade_usd: 100.0, max_position_pct: 10.0, slippage_bps_buy: 0, slippage_bps_sell: 0, fee_bps: 0, ..Default::default() };
        let mut book = Book::new(500.0, &[("L".into(), 1.0)]);
        // Lane budget 500, position cap 10% = $50: first buy $40, second only $10.
        let d = book.decide(&cfg, &DefaultCopy, &signal(Side::Buy, 1000.0, 1.0), &no_marks);
        book.apply(&cfg, "L", "M", &d, 1.0);
        assert_eq!(book.decide(&cfg, &DefaultCopy, &signal(Side::Buy, 1000.0, 1.0), &no_marks), Decision::Buy { usd: 10.0 });
        // Sell all at 3x: $120 back; lane refills to its $500 budget, $80 profit goes to reserve.
        let d = book.decide(&cfg, &DefaultCopy, &signal(Side::Sell, 1.0, 1.0), &no_marks);
        book.apply(&cfg, "L", "M", &d, 3.0);
        assert!((book.lanes["L"].cash - 500.0).abs() < 1e-9 && (book.reserve - 80.0).abs() < 1e-9);
        assert!((book.equity(&no_marks) - 580.0).abs() < 1e-9);
    }

    #[test]
    fn weights_normalize_by_mode() {
        let ws = vec!["a".to_string(), "b".into(), "c".into()];
        let by_rank = CopyConfig { weighting: Weighting::ByRank, ..Default::default() }.weights_for(&ws);
        assert!((by_rank[0].1 - 0.5).abs() < 1e-9 && (by_rank[2].1 - 1.0 / 6.0).abs() < 1e-9);
        let custom = CopyConfig { weighting: Weighting::Custom, leaders: vec![LeaderPick { wallet: "a".into(), weight: 3.0 }, LeaderPick { wallet: "b".into(), weight: 1.0 }], ..Default::default() };
        assert!((custom.weights_for(&ws[..2])[0].1 - 0.75).abs() < 1e-9);
    }

    #[test]
    fn real_swap_amounts_update_the_book_like_paper_fills() {
        let cfg = CopyConfig { compound: false, ..Default::default() };
        let mut book = Book::new(100.0, &[("L".into(), 1.0)]);
        // Spent $1.00 (fee $0.003 inside it) for 40 tokens.
        let buy = book.apply_actual(&cfg, "L", "M", Side::Buy, 40.0, 1.0, 0.003).unwrap();
        assert_eq!((buy.price, book.lanes["L"].cash), (0.025, 99.0));
        // Half sold for $1.50: realized $1.00; the $0.50 above the budget goes to the reserve.
        let sell = book.apply_actual(&cfg, "L", "M", Side::Sell, 20.0, 1.5, 0.0045).unwrap();
        assert!((sell.realized.unwrap() - 1.0).abs() < 1e-9);
        assert_eq!(book.lanes["L"].positions["M"].amount, 20.0);
        assert!((book.cash() - 100.5).abs() < 1e-9 && (book.reserve - 0.5).abs() < 1e-9);
        // Selling more than the lane holds sells what it holds.
        let rest = book.apply_actual(&cfg, "L", "M", Side::Sell, 25.0, 2.0, 0.0).unwrap();
        assert_eq!(rest.token_amount, 20.0);
        assert!(!book.lanes["L"].positions.contains_key("M"));
        assert!((book.reserve - 2.5).abs() < 1e-9 && book.lanes["L"].cash == 100.0);
        assert!(book.apply_actual(&cfg, "nobody", "M", Side::Buy, 1.0, 1.0, 0.0).is_none());
    }

    #[test]
    fn presets_are_valid() {
        for (_, _, _, c) in presets() { c.validate().unwrap(); }
    }
}
