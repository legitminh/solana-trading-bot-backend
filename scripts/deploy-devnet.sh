#!/usr/bin/env bash
# Deploys agent_vault to devnet with the platform key, then turns devnet on in .env
# alongside the networks already there (localnet keeps running).
# The platform key needs ~2.5 SOL on devnet: https://faucet.solana.com
set -euo pipefail
cd "$(dirname "$0")/.."
KEY=onchain/keys/platform.json
echo "platform key: $(solana-keygen pubkey $KEY)  balance: $(solana balance -u devnet -k $KEY)"
solana program deploy -u devnet --keypair "$KEY" \
  --program-id onchain/target/deploy/agent_vault-keypair.json onchain/target/deploy/agent_vault.so
if grep -q '^DEVNET_RPC_URL=' .env; then :
elif grep -q '^# *DEVNET_RPC_URL=' .env; then sed -i.bak 's|^# *DEVNET_RPC_URL=.*|DEVNET_RPC_URL=https://api.devnet.solana.com|' .env && rm .env.bak
else printf '\nDEVNET_RPC_URL=https://api.devnet.solana.com\n' >> .env; fi
echo "Deployed. Restart the server; it creates devnet's program config and test USDC mint on first start."
