-- Copy agents graduate paper → devnet → mainnet, keeping one ledger.
-- Version 2 ledger rows also hash the network and the agent's own transaction.
ALTER TABLE paper_ledger ADD COLUMN network TEXT NOT NULL DEFAULT 'paper';
ALTER TABLE paper_ledger ADD COLUMN tx_signature TEXT;
ALTER TABLE paper_ledger ADD COLUMN version SMALLINT NOT NULL DEFAULT 1;
-- Equity points per network, so a chart never mixes paper and real balances.
ALTER TABLE paper_equity ADD COLUMN network TEXT NOT NULL DEFAULT 'paper';
-- What the current network's book started with: the rules' practice balance on
-- paper, the vault's USDC when promoted to a chain. NULL means the practice balance.
ALTER TABLE agents ADD COLUMN book_start_usd DOUBLE PRECISION;
