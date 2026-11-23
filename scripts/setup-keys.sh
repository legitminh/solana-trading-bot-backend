#!/usr/bin/env bash
# Creates the platform keypair (fee payer + program config admin) and .env.
set -euo pipefail
cd "$(dirname "$0")/.."
mkdir -p onchain/keys
[ -f onchain/keys/platform.json ] || solana-keygen new --no-bip39-passphrase -s -o onchain/keys/platform.json >/dev/null
if [ ! -f .env ]; then
  sed "s/^AGENT_MASTER_KEY=.*/AGENT_MASTER_KEY=$(openssl rand -hex 32)/; s/^PROGRAM_ID=.*/PROGRAM_ID=$(solana-keygen pubkey onchain/target/deploy/agent_vault-keypair.json)/" .env.example > .env
fi
echo "platform key: $(solana-keygen pubkey onchain/keys/platform.json)"
