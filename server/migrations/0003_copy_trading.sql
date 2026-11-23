-- Copy trading: tracked wallets, their swaps, computed stats, and paper-trading
-- agents with a tamper-evident ledger.

ALTER TABLE agents ADD COLUMN kind TEXT NOT NULL DEFAULT 'dca' CHECK (kind IN ('dca', 'copy'));
ALTER TABLE agents ADD COLUMN copy_config JSONB;
ALTER TABLE agents ADD COLUMN paper_started_at TIMESTAMPTZ;
ALTER TABLE agents ADD COLUMN paper_reserve_usd DOUBLE PRECISION NOT NULL DEFAULT 0;
ALTER TABLE agents ADD COLUMN paper_fees_usd DOUBLE PRECISION NOT NULL DEFAULT 0;
-- SOL price when paper trading started, for the hold-SOL benchmark.
ALTER TABLE agents ADD COLUMN paper_sol_start DOUBLE PRECISION;

-- Wallets anyone may rank or follow. History is fetched once and then polled.
CREATE TABLE wallets (
    address          TEXT PRIMARY KEY,
    label            TEXT,
    added_by         UUID REFERENCES users(id) ON DELETE SET NULL,
    -- Oldest activity we can prove (from an age probe or the oldest fetched tx).
    known_since      TIMESTAMPTZ,
    -- Earliest timestamp our swap history fully covers (we hold every swap after it).
    covered_from     TIMESTAMPTZ,
    newest_signature TEXT,
    sync_state       TEXT NOT NULL DEFAULT 'pending' CHECK (sync_state IN ('pending', 'syncing', 'ready', 'error')),
    sync_error       TEXT,
    synced_at        TIMESTAMPTZ,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- One row per swap: a single token traded against SOL or a USD stablecoin.
CREATE TABLE wallet_trades (
    wallet       TEXT NOT NULL REFERENCES wallets(address) ON DELETE CASCADE,
    signature    TEXT NOT NULL,
    ts           TIMESTAMPTZ NOT NULL,
    side         TEXT NOT NULL CHECK (side IN ('buy', 'sell')),
    mint         TEXT NOT NULL,
    token_amount DOUBLE PRECISION NOT NULL,
    quote        TEXT NOT NULL CHECK (quote IN ('SOL', 'USD')),
    quote_amount DOUBLE PRECISION NOT NULL,
    -- quote_amount in USD at the time of the trade (SOL valued at that day's price).
    usd          DOUBLE PRECISION,
    PRIMARY KEY (wallet, signature)
);
CREATE INDEX wallet_trades_ts_idx ON wallet_trades(wallet, ts);
CREATE INDEX wallet_trades_mint_idx ON wallet_trades(mint, ts);

CREATE TABLE wallet_stats (
    wallet        TEXT NOT NULL REFERENCES wallets(address) ON DELETE CASCADE,
    window_days   INT NOT NULL,
    full_history  BOOLEAN NOT NULL,
    span_days     DOUBLE PRECISION NOT NULL,
    pnl_usd       DOUBLE PRECISION NOT NULL,
    realized_usd  DOUBLE PRECISION NOT NULL,
    unrealized_usd DOUBLE PRECISION NOT NULL,
    volume_usd    DOUBLE PRECISION NOT NULL,
    roi           DOUBLE PRECISION,
    trades        INT NOT NULL,
    closed        INT NOT NULL,
    win_rate      DOUBLE PRECISION,
    max_drawdown_usd DOUBLE PRECISION NOT NULL,
    profit_factor DOUBLE PRECISION,
    computed_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (wallet, window_days)
);

CREATE TABLE sol_prices (
    day DATE PRIMARY KEY,
    usd DOUBLE PRECISION NOT NULL
);

-- Paper positions per lane (agent, leader, token).
CREATE TABLE paper_positions (
    agent_id  UUID NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    leader    TEXT NOT NULL,
    mint      TEXT NOT NULL,
    amount    DOUBLE PRECISION NOT NULL,
    cost_usd  DOUBLE PRECISION NOT NULL,
    PRIMARY KEY (agent_id, leader, mint)
);

CREATE TABLE paper_lanes (
    agent_id  UUID NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    leader    TEXT NOT NULL,
    weight    DOUBLE PRECISION NOT NULL,
    budget_usd DOUBLE PRECISION NOT NULL,
    cash_usd  DOUBLE PRECISION NOT NULL,
    PRIMARY KEY (agent_id, leader)
);

-- Append-only. hash = sha256(prev_hash || canonical entry); the agent key signs hash.
CREATE TABLE paper_ledger (
    seq             BIGINT NOT NULL,
    agent_id        UUID NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    ts              TIMESTAMPTZ NOT NULL,
    kind            TEXT NOT NULL,
    leader          TEXT,
    leader_signature TEXT,
    mint            TEXT,
    token_amount    DOUBLE PRECISION,
    usd             DOUBLE PRECISION,
    fee_usd         DOUBLE PRECISION,
    price_usd       DOUBLE PRECISION,
    price_source    TEXT,
    note            TEXT,
    prev_hash       TEXT NOT NULL,
    hash            TEXT NOT NULL,
    agent_signature TEXT NOT NULL,
    PRIMARY KEY (agent_id, seq)
);

CREATE TABLE paper_equity (
    agent_id      UUID NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    ts            TIMESTAMPTZ NOT NULL,
    equity_usd    DOUBLE PRECISION NOT NULL,
    cash_usd      DOUBLE PRECISION NOT NULL,
    benchmark_usd DOUBLE PRECISION NOT NULL,
    PRIMARY KEY (agent_id, ts)
);

CREATE TABLE backtests (
    id         UUID PRIMARY KEY,
    agent_id   UUID NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    config     JSONB NOT NULL,
    result     JSONB NOT NULL
);
CREATE INDEX backtests_agent_idx ON backtests(agent_id, created_at DESC);
