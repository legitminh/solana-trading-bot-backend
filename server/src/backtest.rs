//! Walk-forward backtest: the honest way to ask "would copying strong wallets
//! have made money?"
//!
//! 1. Pick a cutoff T0 = now − test period.
//! 2. Rank every tracked wallet with the agent's rules using only data up to T0
//!    (prices included), so no future information leaks into the choice.
//! 3. Copy the top leaders from T0 to now through the same `Book` the live
//!    paper trader uses, filling at each leader's own price plus slippage and fees.
//! 4. Compare with simply holding SOL over the same days.
//!
//! The agent's hand-picked leaders are also replayed over the same period, and
//! labelled as hindsight, because they were picked with today's rankings.

use crate::analytics::{window_stats, Coverage, WindowStats};
use crate::copytrade::{median, Book, CopyConfig, RankBy};
use crate::market::{Side, Trade};
use crate::strategy::{Decision, SignalView};
use chrono::{DateTime, Duration, NaiveDate, Timelike, Utc};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};

pub struct WalletData {
    pub address: String,
    pub trades: Vec<Trade>,
    pub coverage: Coverage,
}

pub struct Universe {
    pub wallets: Vec<WalletData>,
    pub sol: BTreeMap<NaiveDate, f64>,
    prices: HashMap<String, Vec<(DateTime<Utc>, f64)>>,
}

impl Universe {
    pub fn new(mut wallets: Vec<WalletData>, sol: BTreeMap<NaiveDate, f64>) -> Self {
        let mut prices: HashMap<String, Vec<(DateTime<Utc>, f64)>> = HashMap::new();
        for w in &mut wallets {
            w.trades.sort_by_key(|t| t.ts);
            for t in &w.trades {
                if let Some(p) = t.price_usd() {
                    prices.entry(t.mint.clone()).or_default().push((t.ts, p));
                }
            }
        }
        for v in prices.values_mut() {
            v.sort_by_key(|(ts, _)| *ts);
        }
        Self { wallets, sol, prices }
    }

    /// Last traded price of `mint` at or before `at`, from any tracked wallet.
    pub fn price_at(&self, mint: &str, at: DateTime<Utc>) -> Option<f64> {
        let v = self.prices.get(mint)?;
        let i = v.partition_point(|(ts, _)| *ts <= at);
        (i > 0).then(|| v[i - 1].1)
    }

    pub fn sol_at(&self, day: NaiveDate) -> Option<f64> {
        self.sol.range(..=day).next_back().map(|(_, p)| *p)
    }

    /// Ranks wallets as of `at` with the agent's filters; best first.
    pub fn rank(&self, cfg: &CopyConfig, at: DateTime<Utc>) -> Vec<(String, WindowStats)> {
        let mut out: Vec<(String, WindowStats)> = self
            .wallets
            .iter()
            .map(|w| {
                let upto: Vec<Trade> = w.trades.iter().filter(|t| t.ts <= at).cloned().collect();
                let marks: HashMap<String, f64> = upto.iter().filter_map(|t| self.price_at(&t.mint, at).map(|p| (t.mint.clone(), p))).collect();
                (w.address.clone(), window_stats(&upto, cfg.window_days, at, w.coverage, &marks))
            })
            .filter(|(_, s)| {
                (!cfg.require_full_history || s.full_history)
                    && s.trades >= cfg.min_trades
                    && s.win_rate.unwrap_or(0.0) >= cfg.min_win_rate
                    && s.pnl_usd > 0.0
            })
            .collect();
        let key = |s: &WindowStats| match cfg.rank_by {
            RankBy::Pnl => s.pnl_usd,
            RankBy::Roi => s.roi.unwrap_or(f64::MIN),
            RankBy::WinRate => s.win_rate.unwrap_or(f64::MIN),
            RankBy::ProfitFactor => s.profit_factor.unwrap_or(f64::MIN),
        };
        out.sort_by(|a, b| key(&b.1).total_cmp(&key(&a.1)));
        out
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CurvePoint {
    pub day: NaiveDate,
    pub equity: f64,
    pub benchmark: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct LeaderResult {
    pub wallet: String,
    pub weight: f64,
    pub pnl_usd: f64,
    pub copied: usize,
    /// The leader's stats at the moment they were chosen.
    pub chosen_with: Option<WindowStats>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FillRow {
    pub ts: DateTime<Utc>,
    pub leader: String,
    /// The leader's own transaction this fill copied, so it can be checked on an explorer.
    pub leader_signature: String,
    /// What the leader spent or received in that transaction.
    pub leader_usd: f64,
    pub side: Side,
    pub mint: String,
    pub usd: f64,
    pub price: f64,
    pub realized: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SimResult {
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
    pub start_usd: f64,
    pub end_equity: f64,
    pub return_pct: f64,
    /// Open positions counted at zero: the floor if every holding went to nothing.
    pub realized_only_return_pct: f64,
    pub benchmark_return_pct: Option<f64>,
    pub max_drawdown_pct: f64,
    pub sharpe: Option<f64>,
    pub buys: usize,
    pub sells: usize,
    pub win_rate: Option<f64>,
    pub fees_usd: f64,
    pub open_positions: i64,
    pub skipped: BTreeMap<String, usize>,
    pub leaders: Vec<LeaderResult>,
    pub curve: Vec<CurvePoint>,
    pub recent_fills: Vec<FillRow>,
}

pub fn simulate(u: &Universe, cfg: &CopyConfig, leaders: &[(String, f64)], stats: &HashMap<String, WindowStats>, from: DateTime<Utc>, to: DateTime<Utc>) -> SimResult {
    let strategy = cfg.build_strategy();
    let mut book = Book::new(cfg.starting_usd, leaders);

    // Every leader trade in (from, to], with the leader's position before it.
    struct Event<'a> { t: &'a Trade, leader: &'a str, held_before: f64, median: f64 }
    let mut events: Vec<Event> = Vec::new();
    for (addr, _) in leaders {
        let Some(w) = u.wallets.iter().find(|w| &w.address == addr) else { continue };
        let med = median(w.trades.iter().filter(|t| t.ts <= from).filter_map(|t| t.usd).collect());
        let mut held: HashMap<&str, f64> = HashMap::new();
        for t in &w.trades {
            let h = held.entry(t.mint.as_str()).or_default();
            let before = *h;
            *h = match t.side { Side::Buy => before + t.token_amount, Side::Sell => (before - t.token_amount).max(0.0) };
            if t.ts > from && t.ts <= to {
                events.push(Event { t, leader: addr, held_before: before, median: med });
            }
        }
    }
    events.sort_by_key(|e| e.t.ts);

    let mark_at = |at: DateTime<Utc>| move |m: &str| u.price_at(m, at);
    let sol0 = u.sol_at(from.date_naive());
    let mut curve: Vec<CurvePoint> = Vec::new();
    let mut day = from.date_naive();
    let push_day = |d: NaiveDate, book: &Book, curve: &mut Vec<CurvePoint>| {
        let end = d.and_hms_opt(23, 59, 59).unwrap().and_utc().min(to);
        let bench = match (sol0, u.sol_at(d)) { (Some(a), Some(b)) => cfg.starting_usd * b / a, _ => cfg.starting_usd };
        curve.push(CurvePoint { day: d, equity: book.equity(&mark_at(end)), benchmark: bench });
    };

    let (mut buys, mut sells, mut wins) = (0, 0, 0);
    let mut skipped: BTreeMap<String, usize> = BTreeMap::new();
    let mut copied: HashMap<&str, usize> = HashMap::new();
    let mut fills: Vec<FillRow> = Vec::new();

    for e in &events {
        while day < e.t.ts.date_naive() {
            push_day(day, &book, &mut curve);
            day = day.succ_opt().unwrap();
        }
        let (Some(price), Some(usd)) = (e.t.price_usd(), e.t.usd) else { continue };
        let st = stats.get(e.leader);
        let signal = SignalView {
            leader: e.leader.to_string(),
            side: e.t.side,
            mint: e.t.mint.clone(),
            leader_usd: usd,
            leader_price: price,
            leader_median_usd: e.median,
            leader_sell_fraction: if e.t.side == Side::Sell && e.held_before > 0.0 { (e.t.token_amount / e.held_before).min(1.0) } else { 1.0 },
            leader_weight: book.lanes.get(e.leader).map_or(0.0, |l| l.weight),
            leader_pnl_usd: st.map_or(0.0, |s| s.pnl_usd),
            leader_win_rate: st.and_then(|s| s.win_rate).unwrap_or(0.0),
            hour_utc: e.t.ts.hour(),
        };
        let d = book.decide(cfg, strategy.as_ref(), &signal, &mark_at(e.t.ts));
        if let Decision::Skip { reason } = &d {
            *skipped.entry(reason.clone()).or_default() += 1;
            continue;
        }
        if let Some(f) = book.apply(cfg, e.leader, &e.t.mint, &d, price) {
            *copied.entry(e.leader).or_default() += 1;
            match f.side {
                Side::Buy => buys += 1,
                Side::Sell => { sells += 1; if f.realized.unwrap_or(0.0) > 0.0 { wins += 1 } }
            }
            fills.push(FillRow { ts: e.t.ts, leader: f.leader, leader_signature: e.t.signature.clone(), leader_usd: usd, side: f.side, mint: f.mint, usd: f.usd, price: f.price, realized: f.realized });
        }
    }
    while day <= to.date_naive() {
        push_day(day, &book, &mut curve);
        day = day.succ_opt().unwrap();
    }

    let end_equity = book.equity(&mark_at(to));
    let realized_only = book.cash();
    let mut peak = f64::MIN;
    let mut mdd = 0.0f64;
    for p in &curve {
        peak = peak.max(p.equity);
        if peak > 0.0 { mdd = mdd.max((peak - p.equity) / peak); }
    }
    let rets: Vec<f64> = curve.windows(2).filter(|w| w[0].equity > 0.0).map(|w| w[1].equity / w[0].equity - 1.0).collect();
    let sharpe = (rets.len() >= 10).then(|| {
        let mean = rets.iter().sum::<f64>() / rets.len() as f64;
        let sd = (rets.iter().map(|r| (r - mean).powi(2)).sum::<f64>() / (rets.len() - 1) as f64).sqrt();
        if sd > 0.0 { mean / sd * 365f64.sqrt() } else { 0.0 }
    });
    let pct = |x: f64| (x / cfg.starting_usd - 1.0) * 100.0;
    let leaders_out = leaders
        .iter()
        .map(|(w, weight)| {
            let lane = &book.lanes[w];
            let lane_equity = lane.cash + lane.positions.iter().map(|(m, p)| p.amount * u.price_at(m, to).unwrap_or(0.0)).sum::<f64>();
            LeaderResult { wallet: w.clone(), weight: *weight, pnl_usd: lane_equity - lane.budget, copied: copied.get(w.as_str()).copied().unwrap_or(0), chosen_with: stats.get(w).cloned() }
        })
        .collect::<Vec<_>>();
    // Reserve belongs to no lane; spread it back by weight so per-leader PnL sums to the total.
    let leaders_out = leaders_out
        .into_iter()
        .map(|mut l| { l.pnl_usd += book.reserve * l.weight; l })
        .collect();
    SimResult {
        from,
        to,
        start_usd: cfg.starting_usd,
        end_equity,
        return_pct: pct(end_equity),
        realized_only_return_pct: pct(realized_only),
        benchmark_return_pct: curve.last().map(|p| pct(p.benchmark)).filter(|_| sol0.is_some()),
        max_drawdown_pct: mdd * 100.0,
        sharpe,
        buys,
        sells,
        win_rate: (sells > 0).then(|| wins as f64 / sells as f64),
        fees_usd: book.fees,
        open_positions: book.open_positions(),
        skipped,
        leaders: leaders_out,
        curve,
        recent_fills: fills.iter().rev().take(200).cloned().collect(),
    }
}

#[derive(Debug, Serialize)]
pub struct BacktestResult {
    pub test_days: i64,
    pub ranked_at: DateTime<Utc>,
    pub candidates: usize,
    /// Leaders chosen at T0 with only past data, then copied forward.
    pub walk_forward: Option<SimResult>,
    /// Hindsight replay over the same period: the agent's hand-picked leaders, or
    /// else the wallets that pass its rules today (full-history rule relaxed).
    pub picked: Option<SimResult>,
    /// "hand" or "today": how the `picked` leaders were chosen.
    pub picked_by: Option<&'static str>,
    /// Earliest trade among tracked wallets; a test period that starts before it has nothing to rank.
    pub data_from: Option<DateTime<Utc>>,
    pub notes: Vec<String>,
}

pub fn walk_forward(u: &Universe, cfg: &CopyConfig, test_days: i64, now: DateTime<Utc>) -> BacktestResult {
    let t0 = now - Duration::days(test_days);
    let ranked = u.rank(cfg, t0);
    let mut notes = vec![
        "Fills use each leader's own price plus your slippage and fees. Real fills come later than the leader's, so expect somewhat worse results live.".to_string(),
        "Only wallets added to Tallyhand are candidates. If they were added because they did well recently, results lean optimistic (survivorship bias).".to_string(),
    ];
    let walk_forward = if ranked.is_empty() {
        notes.push(format!("No wallet met your rules on {} with only the data available then, so there is no walk-forward result. Loosen the rules, shorten the window, or add wallets with longer histories.", t0.date_naive()));
        None
    } else {
        let top: Vec<String> = ranked.iter().take(cfg.max_leaders).map(|(w, _)| w.clone()).collect();
        let weights = cfg.weights_for(&top);
        let stats: HashMap<String, WindowStats> = ranked.into_iter().take(cfg.max_leaders).collect();
        Some(simulate(u, cfg, &weights, &stats, t0, now))
    };
    let (wallets, picked_by) = if !cfg.leaders.is_empty() {
        (cfg.leaders.iter().map(|l| l.wallet.clone()).collect::<Vec<_>>(), "hand")
    } else {
        let today = u.rank(&CopyConfig { require_full_history: false, ..cfg.clone() }, now);
        (today.into_iter().take(cfg.max_leaders).map(|(w, _)| w).collect(), "today")
    };
    let picked = (!wallets.is_empty()).then(|| {
        let weights = cfg.weights_for(&wallets);
        let stats: HashMap<String, WindowStats> = u.rank(&CopyConfig { require_full_history: false, min_trades: 0, min_win_rate: 0.0, ..cfg.clone() }, now)
            .into_iter().filter(|(w, _)| wallets.contains(w)).collect();
        simulate(u, cfg, &weights, &stats, t0, now)
    });
    if u.sol.is_empty() {
        notes.push("No SOL price history was available, so the SOL benchmark is missing.".into());
    }
    let data_from = u.wallets.iter().filter_map(|w| w.trades.first().map(|t| t.ts)).min();
    BacktestResult { test_days, ranked_at: t0, candidates: u.wallets.len(), walk_forward, picked_by: picked.as_ref().map(|_| picked_by), picked, data_from, notes }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::market::Quote;

    fn trade(ts: DateTime<Utc>, side: Side, mint: &str, tokens: f64, usd: f64) -> Trade {
        Trade { signature: format!("{}{mint}{tokens}", ts.timestamp()), ts, side, mint: mint.into(), token_amount: tokens, quote: Quote::USD, quote_amount: usd, usd: Some(usd) }
    }

    /// Wallet "good" wins before and after T0; "lucky" wins only after T0.
    fn universe(now: DateTime<Utc>) -> Universe {
        let d = |n: i64| now - Duration::days(n);
        let cov = Coverage { known_since: Some(d(400)), covered_from: Some(d(400)) };
        let mut good = vec![];
        let mut lucky = vec![];
        for i in 0..40 {
            let day = 200 - i * 5; // every 5 days from 200 to 5 days ago
            let mint = format!("T{i}");
            good.push(trade(d(day), Side::Buy, &mint, 1000.0, 1000.0));
            good.push(trade(d(day) + Duration::hours(6), Side::Sell, &mint, 1000.0, 1300.0));
            if day < 90 {
                lucky.push(trade(d(day) + Duration::hours(1), Side::Buy, &format!("L{i}"), 100.0, 1000.0));
                lucky.push(trade(d(day) + Duration::hours(2), Side::Sell, &format!("L{i}"), 100.0, 5000.0));
            }
        }
        let sol = (0..400).map(|i| ((now - Duration::days(i)).date_naive(), 100.0)).collect();
        let young = Coverage { known_since: Some(d(95)), covered_from: Some(d(95)) };
        Universe::new(vec![WalletData { address: "good".into(), trades: good, coverage: cov }, WalletData { address: "lucky".into(), trades: lucky, coverage: young }], sol)
    }

    #[test]
    fn ranks_without_look_ahead_and_profits_out_of_sample() {
        let now = Utc::now();
        let u = universe(now);
        let cfg = CopyConfig { window_days: 90, max_leaders: 1, min_trades: 10, min_leader_trade_usd: 100.0, sizing_value: 50.0, max_trade_usd: 100.0, slippage_bps_buy: 0, slippage_bps_sell: 0, fee_bps: 0, ..Default::default() };
        // At T0 (90 days ago) "lucky" has no history yet, so only "good" qualifies.
        let r = walk_forward(&u, &cfg, 90, now);
        let wf = r.walk_forward.expect("a walk-forward result");
        assert_eq!(wf.leaders[0].wallet, "good");
        // ~17 round trips at +30% on $50 each.
        assert!(wf.return_pct > 5.0 && wf.sells >= 15, "{} {}", wf.return_pct, wf.sells);
        assert_eq!(wf.benchmark_return_pct, Some(0.0));
        assert!(wf.max_drawdown_pct < 1e-9);
        // Today "lucky" ranks first on 90-day PnL: hindsight would have picked it.
        assert_eq!(u.rank(&cfg, now)[0].0, "lucky");
        assert_eq!(r.picked_by, Some("today"));
        assert_eq!(r.picked.as_ref().unwrap().leaders[0].wallet, "lucky");
        // Every fill points at the leader transaction it copied.
        let sigs: Vec<&str> = u.wallets[0].trades.iter().map(|t| t.signature.as_str()).collect();
        assert!(wf.recent_fills.iter().all(|f| f.leader == "good" && sigs.contains(&f.leader_signature.as_str()) && f.leader_usd > 0.0));
        assert_eq!(r.data_from, u.wallets.iter().map(|w| w.trades[0].ts).min());
    }

    #[test]
    fn no_wallet_at_t0_still_replays_todays_wallets() {
        let now = Utc::now();
        let u = universe(now);
        // 300 days ago neither wallet had traded, so nothing can be ranked then.
        let cfg = CopyConfig { window_days: 90, max_leaders: 1, min_trades: 10, ..Default::default() };
        let r = walk_forward(&u, &cfg, 300, now);
        assert!(r.walk_forward.is_none());
        assert_eq!(r.picked_by, Some("today"));
        assert!(r.picked.is_some());
    }

    #[test]
    fn full_history_rule_drops_young_wallets_at_t0() {
        let now = Utc::now();
        let u = universe(now);
        // "lucky" is 95 days old: it cannot show a 180-day record.
        let mut cfg = CopyConfig { window_days: 180, min_trades: 1, ..Default::default() };
        let names = |c: &CopyConfig| u.rank(c, now).into_iter().map(|(w, _)| w).collect::<Vec<_>>();
        assert_eq!(names(&cfg), vec!["good"]);
        cfg.require_full_history = false;
        assert_eq!(names(&cfg), vec!["lucky", "good"]);
        // A 365-day window 90 days ago starts 455 days back, before even "good" existed.
        cfg = CopyConfig { window_days: 365, min_trades: 1, ..Default::default() };
        assert!(u.rank(&cfg, now - Duration::days(90)).is_empty());
    }
}
