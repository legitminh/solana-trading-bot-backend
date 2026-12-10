-- Market watch: every trade the server observes (sampled from DEX programs or
-- seen on watched wallets), automatic wallet discovery, and admin sessions.

-- How a session signed in: 'password', 'google' or 'github'. Admin needs a verified sign-in.
ALTER TABLE sessions ADD COLUMN method TEXT NOT NULL DEFAULT 'password';

-- 'user' (added by someone) or 'discovered' (promoted automatically from a large trade).
ALTER TABLE wallets ADD COLUMN origin TEXT NOT NULL DEFAULT 'user' CHECK (origin IN ('user', 'discovered'));
-- Newest signature of any kind, for a 1-credit "anything new?" check before a full fetch.
ALTER TABLE wallets ADD COLUMN last_seen_signature TEXT;

-- Live observations. Historical backfill stays in wallet_trades.
CREATE TABLE market_trades (
    signature    TEXT NOT NULL,
    wallet       TEXT NOT NULL,
    ts           TIMESTAMPTZ NOT NULL,
    side         TEXT NOT NULL CHECK (side IN ('buy', 'sell')),
    mint         TEXT NOT NULL,
    token_amount DOUBLE PRECISION NOT NULL,
    quote        TEXT NOT NULL CHECK (quote IN ('SOL', 'USD')),
    quote_amount DOUBLE PRECISION NOT NULL,
    usd          DOUBLE PRECISION,
    -- 'discovery' (program sample), 'watch' (qualifying wallet) or 'follow' (a running agent's leader).
    source       TEXT NOT NULL,
    seen_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (signature, wallet)
);
CREATE INDEX market_trades_ts_idx ON market_trades(ts DESC);
CREATE INDEX market_trades_wallet_idx ON market_trades(wallet, ts DESC);

CREATE TABLE discovery_runs (
    id        BIGSERIAL PRIMARY KEY,
    at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    program   TEXT NOT NULL,
    fetched   INT NOT NULL,
    trades    INT NOT NULL,
    new_trades INT NOT NULL,
    promoted  INT NOT NULL,
    error     TEXT
);
