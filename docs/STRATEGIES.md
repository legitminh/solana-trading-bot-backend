# Copy-trading strategies

A copy agent turns each trade by a followed wallet (a *signal*) into a decision:
buy, sell, or skip. Decisions go through three layers, in order:

1. **Rules** (`CopyConfig`, set in the app): minimum leader trade, sizing, sell policy.
   They produce the *plan*.
2. **Strategy** (optional code): sees the signal, the agent's book and the plan,
   and may keep, resize or veto it.
3. **Hard limits** (always, after the strategy): the per-trade cap, the per-token
   position cap, and the wallet's lane cash. Code can make trades smaller or
   skip them, but never larger than the limits.

The same code path runs in the backtester (`server/src/backtest.rs`) and in live
paper trading (`server/src/paper.rs`), so a tested strategy behaves the same way live.

## Option 1: a Rhai script (any user, in the app)

[Rhai](https://rhai.rs) is a small scripting language with Rust-like syntax.
Scripts run on the server in a sandbox: no files, network, imports or `eval`,
at most 50,000 operations per call, and limits on string, array and map sizes.
A script that errors or runs too long **skips** that signal; it never trades blind.

Define one function:

```rust
fn on_signal(signal, book, plan) {
    // return () to keep the plan
}
```

### `signal`: the leader's trade

| field | meaning |
|---|---|
| `leader` | leader wallet address |
| `side` | `"buy"` or `"sell"` |
| `mint` | token mint address |
| `leader_usd` | size of the leader's trade in USD |
| `leader_price` | USD per token at the leader's fill |
| `leader_median_usd` | the leader's typical trade size |
| `leader_sell_fraction` | share of their position this sell closes (1.0 on buys) |
| `leader_weight` | this leader's share of your balance (0–1) |
| `leader_pnl_usd` | the leader's PnL over your ranking period |
| `leader_win_rate` | the leader's win rate over your ranking period (0–1) |
| `hour_utc` | hour of the trade, 0–23 |

### `book`: your agent right now

| field | meaning |
|---|---|
| `equity_usd` | cash + open positions at current prices |
| `cash_usd` | all cash, including profits set aside |
| `lane_cash_usd` | cash left in this leader's budget |
| `lane_budget_usd` | this leader's budget |
| `position_usd` | cost of what you hold of this token from this leader |
| `open_positions` | number of open positions |

### `plan`: what the rules decided

`#{ action: "buy", usd: 25.0 }`, `#{ action: "sell", fraction: 0.5 }` or
`#{ action: "skip", reason: "..." }`.

### Return values

| return | effect |
|---|---|
| `()` or `true` | keep the plan |
| `false` | skip |
| a number | buy: spend that many USD · sell: sell that fraction (0–1) |
| `#{ action: "skip", reason: "too late in the day" }` | skip, with a reason shown in the ledger |
| `#{ action: "buy", usd: 40 }` / `#{ action: "sell", fraction: 1.0 }` | explicit decision |

### Examples

Only copy leaders who win most of their trades:

```rust
fn on_signal(signal, book, plan) {
    if signal.side == "buy" && signal.leader_win_rate < 0.55 { return false; }
}
```

Size by conviction: copy bigger when the leader trades bigger than usual.

```rust
fn on_signal(signal, book, plan) {
    if plan.action != "buy" || signal.leader_median_usd <= 0.0 { return (); }
    let x = signal.leader_usd / signal.leader_median_usd;
    if x < 0.5 { x = 0.5; }
    if x > 2.0 { x = 2.0; }
    plan.usd * x
}
```

Take profit faster than the leader: always sell everything when they start selling.

```rust
fn on_signal(signal, book, plan) {
    if signal.side == "sell" { 1.0 }
}
```

Keep a cash buffer: stop buying once less than 20% of the leader's budget is left.

```rust
fn on_signal(signal, book, plan) {
    if signal.side == "buy" && book.lane_cash_usd < book.lane_budget_usd * 0.2 {
        return #{ action: "skip", reason: "keeping 20% in cash" };
    }
}
```

Check a script before saving: the app's **check script on sample signals** button,
or `POST /api/copy/check-script {"script": "..."}`, runs it on three sample
signals and shows each decision or error.

## Option 2: Rust (server operators)

For logic that needs more than a script (state across signals, outside data,
heavy maths), implement the trait in `server/src/strategy.rs`:

```rust
pub trait Strategy: Send + Sync {
    fn on_signal(&self, signal: &SignalView, book: &BookView, default: Decision) -> Decision;
}
```

Then register it by name in `builtin()` and describe it in `BUILTIN_NAMES`; it
appears in the app's strategy list. `ConvictionSizing` in the same file is a
complete example. Add unit tests beside it, and run the backtester
(`backtest::walk_forward`) on it, the same way `backtest.rs`'s tests do.

Rust strategies run in the server process with full access, so only the
operator adds them. User code goes through Rhai.

## Testing a strategy honestly

Use **Prove it** in the app, or `POST /api/agents/:id/backtest {"test_days": 90}`.
The test is walk-forward: wallets are ranked only on data available at the
start date, then copied forward to today, against holding SOL. Read
[PROOF.md](PROOF.md) for what the numbers do and do not show.
