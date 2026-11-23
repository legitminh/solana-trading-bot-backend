#!/usr/bin/env bash
# Deploys agent_vault to devnet with the platform key, then points .env at devnet.
# The platform key needs ~2.5 SOL on devnet: https://faucet.solana.com
set -euo pipefail
cd "$(dirname "$0")/.."
KEY=onchain/keys/platform.json
echo "platform key: $(solana-keygen pubkey $KEY)  balance: $(solana balance -u devnet -k $KEY)"
solana program deploy -u devnet --keypair "$KEY" \
  --program-id onchain/target/deploy/agent_vault-keypair.json onchain/target/deploy/agent_vault.so
sed -i.bak -e 's#^SOLANA_CLUSTER=.*#SOLANA_CLUSTER=devnet#' -e 's#^SOLANA_RPC_URL=.*#SOLANA_RPC_URL=https://api.devnet.solana.com#' .env && rm .env.bak
echo "Deployed. Restart the server; it creates the program config and test USDC mint on first start."
