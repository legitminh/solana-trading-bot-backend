#!/usr/bin/env bash
# Builds the Anchor program in the official image (no local Anchor install needed).
set -euo pipefail
cd "$(dirname "$0")/../onchain"
docker run --rm --platform linux/amd64 -v "$PWD":/workdir -v agent-vault-cargo:/root/.cargo/registry \
  -w /workdir solanafoundation/anchor:v0.31.1 anchor build
cp target/idl/agent_vault.json ../idl/agent_vault.json 2>/dev/null || true
