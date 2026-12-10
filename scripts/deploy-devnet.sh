#!/usr/bin/env bash
# Builds agent_vault for sBPF v3 and deploys it to devnet with the platform key,
# then turns devnet on in .env alongside the networks already there.
# Devnet accepts only sBPF v3 deployments (SIMD-0500), which the Anchor 0.31 image
# cannot build, so this uses the official Agave 4.4 build image. (build-program.sh
# keeps the v0 build that the LiteSVM tests and older validators load.)
# The platform key needs ~2 SOL on devnet: https://faucet.solana.com
set -euo pipefail
cd "$(dirname "$0")/.."
KEY=onchain/keys/platform.json
PUBKEY=$(solana-keygen pubkey "$KEY")
# Deploying costs about 1.3 SOL (rent for the 0.5 MB program) plus fees; the server
# then needs some for the program config and agents' transaction fees.
NEED=2
balance() { solana balance -u devnet "$PUBKEY" | awk '{print $1}'; }
echo "platform key: $PUBKEY  balance: $(balance) SOL"
if awk -v b="$(balance)" -v n="$NEED" 'BEGIN { exit !(b < n) }'; then
  echo "asking the devnet faucet for 2 SOL..."
  solana airdrop 2 "$PUBKEY" -u devnet >/dev/null 2>&1 && sleep 5 || true
fi
if awk -v b="$(balance)" -v n="$NEED" 'BEGIN { exit !(b < n) }'; then
  cat <<MSG

The platform key needs at least $NEED devnet SOL and has $(balance). The command-line
faucet is rate limited, so fund it in the browser, then run this script again:

  1. Open https://faucet.solana.com (signing in with GitHub raises the limit).
  2. Paste this address: $PUBKEY
  3. Pick devnet and request SOL until it holds $NEED or more.

Nothing was deployed and no SOL was spent.
MSG
  exit 1
fi
# A failed deploy leaves its buffer holding the program's rent: close any to get it back.
solana program close --buffers -u devnet --keypair "$KEY" >/dev/null 2>&1 || true

echo "building for sBPF v3..."
docker run --rm --platform linux/amd64 -v "$PWD/onchain":/workdir -v agent-vault-cargo-v4:/root/.cargo/registry -w /workdir \
  solanafoundation/solana-verifiable-build:4.4.2 \
  cargo build-sbf --manifest-path programs/agent_vault/Cargo.toml --arch v3 --sbf-out-dir /workdir/target/deploy-v3
# The build makes a fresh program keypair; the program keeps its own id.
rm -f onchain/target/deploy-v3/agent_vault-keypair.json
SO=onchain/target/deploy-v3/agent_vault.so
[ "$(od -An -tu4 -j48 -N4 "$SO" | tr -d ' ')" = 3 ] || { echo "the build is not sBPF v3"; exit 1; }

solana program deploy -u devnet --keypair "$KEY" \
  --program-id onchain/target/deploy/agent_vault-keypair.json "$SO"
if grep -q '^DEVNET_RPC_URL=' .env; then :
elif grep -q '^# *DEVNET_RPC_URL=' .env; then sed -i.bak 's|^# *DEVNET_RPC_URL=.*|DEVNET_RPC_URL=https://api.devnet.solana.com|' .env && rm .env.bak
else printf '\nDEVNET_RPC_URL=https://api.devnet.solana.com\n' >> .env; fi
echo "Deployed. Restart the server; it creates devnet's program config and test USDC mint on first start."
