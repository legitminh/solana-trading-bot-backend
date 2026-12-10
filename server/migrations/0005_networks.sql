-- Each agent lives on one network: paper (simulated), localnet, devnet or mainnet.
-- Vault (dca) agents are moved onto the server's configured network at startup.
ALTER TABLE agents ADD COLUMN network TEXT NOT NULL DEFAULT 'paper'
    CHECK (network IN ('paper', 'localnet', 'devnet', 'mainnet'));
CREATE INDEX agents_network_idx ON agents(network) WHERE status = 'running';
