CREATE TABLE users (
    id            UUID PRIMARY KEY,
    email         TEXT NOT NULL UNIQUE,
    password_hash TEXT NOT NULL,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE sessions (
    token_hash BYTEA PRIMARY KEY,
    user_id    UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at TIMESTAMPTZ NOT NULL
);
CREATE INDEX sessions_user_idx ON sessions(user_id);

-- Each agent owns an ed25519 keypair. The public key is its identity on-chain
-- (vault.agent) and in signed event records; the secret is AES-256-GCM encrypted.
CREATE TABLE agents (
    id                 UUID PRIMARY KEY,
    user_id            UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name               TEXT NOT NULL,
    pubkey             TEXT NOT NULL UNIQUE,
    secret_enc         BYTEA NOT NULL,
    secret_nonce       BYTEA NOT NULL,
    status             TEXT NOT NULL DEFAULT 'idle' CHECK (status IN ('idle', 'running')),
    interval_secs      BIGINT NOT NULL DEFAULT 60,
    max_usdc_per_trade BIGINT NOT NULL DEFAULT 1000000,
    owner_wallet       TEXT,
    vault_address      TEXT,
    next_run_at        TIMESTAMPTZ,
    created_at         TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX agents_user_idx ON agents(user_id);
CREATE INDEX agents_due_idx ON agents(next_run_at) WHERE status = 'running';

CREATE TABLE agent_events (
    id            BIGSERIAL PRIMARY KEY,
    agent_id      UUID NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    kind          TEXT NOT NULL,
    message       TEXT NOT NULL,
    tx_signature  TEXT,
    lamports      BIGINT,
    usdc          BIGINT,
    -- The agent's ed25519 signature over "<agent_id>|<kind>|<message>|<tx>|<unix ts>"
    agent_signature TEXT NOT NULL,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX agent_events_agent_idx ON agent_events(agent_id, id DESC);
