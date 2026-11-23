#!/usr/bin/env bash
# Starts a local Solana validator with the agent_vault program preloaded.
set -euo pipefail
cd "$(dirname "$0")/../onchain"
mkdir -p .anchor
PROGRAM_ID=$(solana-keygen pubkey target/deploy/agent_vault-keypair.json)
exec solana-test-validator --reset --quiet --ledger .anchor/test-ledger \
  --bpf-program "$PROGRAM_ID" target/deploy/agent_vault.so "$@"
