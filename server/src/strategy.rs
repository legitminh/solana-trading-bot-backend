//! Custom strategies. Every copy signal goes through a `Strategy`, which sees
//! the default decision and may keep, change or veto it.
//!
//! Two ways to write one (see docs/STRATEGIES.md):
//! - **Rhai script** (users, in the app): sandboxed, no I/O, capped operations.
//! - **Rust** (operators): implement `Strategy` and register it in `builtin()`.

use crate::market::Side;
use rhai::{Dynamic, Engine, Map, Scope, AST};
use serde::Serialize;

/// What the agent sees about one leader trade.
#[derive(Debug, Clone, Serialize)]
pub struct SignalView {
    pub leader: String,
    pub side: Side,
    pub mint: String,
    pub leader_usd: f64,
    pub leader_price: f64,
    /// The leader's typical (median) trade size, for conviction-based sizing.
    pub leader_median_usd: f64,
    /// Share of the leader's position this sell closes (1.0 for buys).
    pub leader_sell_fraction: f64,
    pub leader_weight: f64,
    pub leader_pnl_usd: f64,
    pub leader_win_rate: f64,
    pub hour_utc: u32,
}

/// The agent's book, from its own lanes.
#[derive(Debug, Clone, Serialize)]
pub struct BookView {
    pub equity_usd: f64,
    pub cash_usd: f64,
    pub lane_cash_usd: f64,
    pub lane_budget_usd: f64,
    /// Cost basis of the current position in this token on this leader's lane.
    pub position_usd: f64,
    pub open_positions: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub enum Decision {
    Buy { usd: f64 },
    /// Sell this fraction (0..=1] of the lane's position.
    Sell { fraction: f64 },
    Skip { reason: String },
}

pub trait Strategy: Send + Sync {
    fn on_signal(&self, signal: &SignalView, book: &BookView, default: Decision) -> Decision;
}

/// Follows the configured rules unchanged.
pub struct DefaultCopy;
impl Strategy for DefaultCopy {
    fn on_signal(&self, _: &SignalView, _: &BookView, default: Decision) -> Decision {
        default
    }
}

/// Example Rust strategy: scale buys by the leader's conviction (trade size
/// against their median), between 0.5x and 2x of the default size.
pub struct ConvictionSizing;
impl Strategy for ConvictionSizing {
    fn on_signal(&self, s: &SignalView, _: &BookView, default: Decision) -> Decision {
        match default {
            Decision::Buy { usd } if s.leader_median_usd > 0.0 => {
                Decision::Buy { usd: usd * (s.leader_usd / s.leader_median_usd).clamp(0.5, 2.0) }
            }
            other => other,
        }
    }
}

/// Rust strategies selectable by name in the copy config.
pub fn builtin(name: &str) -> Option<Box<dyn Strategy>> {
    match name {
        "default" => Some(Box::new(DefaultCopy)),
        "conviction" => Some(Box::new(ConvictionSizing)),
        _ => None,
    }
}

pub const BUILTIN_NAMES: &[(&str, &str)] = &[
    ("default", "Copy with the rules above, unchanged."),
    ("conviction", "Scale each buy by how large the leader's trade is against their usual size (0.5x to 2x)."),
];

// ---------------------------------------------------------------- Rhai

pub const MAX_SCRIPT_BYTES: usize = 20_000;

fn engine() -> Engine {
    // Standard package only (no_module feature: no imports); nothing touches the host.
    let mut e = Engine::new();
    e.set_max_operations(50_000);
    e.set_max_call_levels(16);
    e.set_max_expr_depths(64, 32);
    e.set_max_string_size(4_096);
    e.set_max_array_size(1_000);
    e.set_max_map_size(200);
    e.disable_symbol("eval");
    e.on_print(|_| {});
    e.on_debug(|_, _, _| {});
    e
}

pub struct ScriptStrategy {
    engine: Engine,
    ast: AST,
}

impl ScriptStrategy {
    pub fn compile(source: &str) -> Result<Self, String> {
        if source.len() > MAX_SCRIPT_BYTES {
            return Err(format!("script is longer than {MAX_SCRIPT_BYTES} bytes"));
        }
        let engine = engine();
        let ast = engine.compile(source).map_err(|e| format!("compile error: {e}"))?;
        if !ast.iter_functions().any(|f| f.name == "on_signal" && f.params.len() == 3) {
            return Err("define fn on_signal(signal, book, plan) { ... }".into());
        }
        Ok(Self { engine, ast })
    }

    pub fn run(&self, s: &SignalView, b: &BookView, default: &Decision) -> Result<Decision, String> {
        let to_map = |v: &dyn erased::Ser| -> Result<Dynamic, String> { v.dynamic() };
        let signal = to_map(s)?;
        let book = to_map(b)?;
        let mut d = Map::new();
        match default {
            Decision::Buy { usd } => { d.insert("action".into(), "buy".into()); d.insert("usd".into(), (*usd).into()); }
            Decision::Sell { fraction } => { d.insert("action".into(), "sell".into()); d.insert("fraction".into(), (*fraction).into()); }
            Decision::Skip { reason } => { d.insert("action".into(), "skip".into()); d.insert("reason".into(), reason.clone().into()); }
        }
        let out: Dynamic = self
            .engine
            .call_fn(&mut Scope::new(), &self.ast, "on_signal", (signal, book, Dynamic::from_map(d)))
            .map_err(|e| format!("runtime error: {e}"))?;
        interpret(out, s.side, default)
    }
}

/// Return values: `()` keeps the default; `false` skips; a number is the buy
/// size in USD or the sell fraction; a map `#{action, usd, fraction, reason}`.
fn interpret(out: Dynamic, side: Side, default: &Decision) -> Result<Decision, String> {
    if out.is_unit() || out.as_bool() == Ok(true) {
        return Ok(default.clone());
    }
    if out.as_bool() == Ok(false) {
        return Ok(Decision::Skip { reason: "skipped by script".into() });
    }
    let num = out.as_float().ok().or_else(|| out.as_int().ok().map(|i| i as f64));
    if let Some(n) = num {
        return Ok(match side {
            Side::Buy if n > 0.0 => Decision::Buy { usd: n },
            Side::Sell if n > 0.0 => Decision::Sell { fraction: n.min(1.0) },
            _ => Decision::Skip { reason: "script returned 0".into() },
        });
    }
    if let Some(map) = out.read_lock::<Map>() {
        let get_f = |k: &str| map.get(k).and_then(|v| v.as_float().ok().or_else(|| v.as_int().ok().map(|i| i as f64)));
        let reason = map.get("reason").map(|r| r.to_string());
        let action = map.get("action").map(|a| a.to_string()).unwrap_or_default();
        return match action.as_str() {
            "skip" => Ok(Decision::Skip { reason: reason.unwrap_or_else(|| "skipped by script".into()) }),
            "buy" if side == Side::Buy => Ok(Decision::Buy { usd: get_f("usd").ok_or("buy needs usd")?.max(0.0) }),
            "sell" if side == Side::Sell => Ok(Decision::Sell { fraction: get_f("fraction").unwrap_or(1.0).clamp(0.0, 1.0) }),
            "buy" | "sell" => Err(format!("script returned {action} for a {} signal", side.as_str())),
            _ => Err("map must have action: \"buy\", \"sell\" or \"skip\"".into()),
        };
    }
    Err(format!("unexpected return value: {out}"))
}

impl Strategy for ScriptStrategy {
    fn on_signal(&self, s: &SignalView, b: &BookView, default: Decision) -> Decision {
        match self.run(s, b, &default) {
            Ok(d) => d,
            Err(e) => Decision::Skip { reason: format!("script error: {e}") },
        }
    }
}

/// serde → Rhai Dynamic without generic trait objects leaking into the API.
mod erased {
    use rhai::Dynamic;
    pub trait Ser {
        fn dynamic(&self) -> Result<Dynamic, String>;
    }
    impl<T: serde::Serialize> Ser for T {
        fn dynamic(&self) -> Result<Dynamic, String> {
            rhai::serde::to_dynamic(self).map_err(|e| e.to_string())
        }
    }
}

/// Sample signals for checking a script before saving it.
pub fn samples() -> Vec<(SignalView, BookView)> {
    let book = BookView { equity_usd: 1000.0, cash_usd: 800.0, lane_cash_usd: 300.0, lane_budget_usd: 400.0, position_usd: 0.0, open_positions: 2 };
    let base = SignalView {
        leader: "Leader111111111111111111111111111111111111".into(),
        side: Side::Buy,
        mint: "DezXAZ8z7PnrnRJjz3wXBoRgixCa6xjnB7YaB1pPB263".into(),
        leader_usd: 850.0,
        leader_price: 0.000021,
        leader_median_usd: 400.0,
        leader_sell_fraction: 1.0,
        leader_weight: 0.4,
        leader_pnl_usd: 12_500.0,
        leader_win_rate: 0.58,
        hour_utc: 14,
    };
    let small = SignalView { leader_usd: 60.0, ..base.clone() };
    let sell = SignalView { side: Side::Sell, leader_sell_fraction: 0.5, ..base.clone() };
    vec![(base, book.clone()), (small, book.clone()), (sell, BookView { position_usd: 40.0, ..book })]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buy() -> (SignalView, BookView) { samples().remove(0) }

    #[test]
    fn script_can_keep_resize_skip_and_return_maps() {
        let (s, b) = buy();
        let d = Decision::Buy { usd: 20.0 };
        let run = |src: &str| ScriptStrategy::compile(src).unwrap().run(&s, &b, &d);
        assert_eq!(run("fn on_signal(s, b, d) { () }"), Ok(d.clone()));
        assert_eq!(run("fn on_signal(s, b, d) { false }"), Ok(Decision::Skip { reason: "skipped by script".into() }));
        assert_eq!(run("fn on_signal(s, b, d) { d.usd * 2.0 }"), Ok(Decision::Buy { usd: 40.0 }));
        assert_eq!(run(r#"fn on_signal(s, b, d) { if s.leader_win_rate < 0.6 { #{action: "skip", reason: "weak"} } }"#), Ok(Decision::Skip { reason: "weak".into() }));
        assert_eq!(run(r#"fn on_signal(s, b, d) { if s.side == "buy" { 15 } }"#), Ok(Decision::Buy { usd: 15.0 }));
    }

    #[test]
    fn sandbox_stops_runaway_and_missing_entry_point() {
        let (s, b) = buy();
        let looped = ScriptStrategy::compile("fn on_signal(s, b, d) { loop { } }").unwrap();
        assert!(looped.run(&s, &b, &Decision::Buy { usd: 1.0 }).unwrap_err().contains("runtime error"));
        assert!(ScriptStrategy::compile("fn other() { 1 }").is_err());
        assert!(ScriptStrategy::compile("fn on_signal(s, b, d) { eval(\"1\") }").is_err());
        // A failing script skips the trade rather than trading blind.
        let bad = ScriptStrategy::compile("fn on_signal(s, b, d) { s.nope.x }").unwrap();
        assert!(matches!(bad.on_signal(&s, &b, Decision::Buy { usd: 1.0 }), Decision::Skip { .. }));
    }

    #[test]
    fn conviction_scales_within_bounds() {
        let (s, b) = buy(); // 850 vs median 400 → 2.125x, capped at 2x
        assert_eq!(ConvictionSizing.on_signal(&s, &b, Decision::Buy { usd: 10.0 }), Decision::Buy { usd: 20.0 });
    }
}
