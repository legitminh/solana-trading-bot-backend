# Tallyhand backend

Rust API server, Postgres, and the `agent_vault` Solana program for automated trading agents.

```
Phantom wallet ──signs──▶ agent_vault program (on-chain)  ◀──signs trade── agent key
      │                    vault PDA per (owner, agent)                       ▲
      │                    · owner: deposit / configure / withdraw / close     │
      ▼                    · agent: trade ≤ cap, once per interval            │
 SvelteKit app ──HTTP──▶ agent-server (axum) ──▶ Postgres                    │
                          · users, sessions, agents (encrypted keys), events   │
                          · scheduler wakes running agents ────────────────────┘
```

- **Users** sign up with Google, GitHub, or email and password (argon2). No wallet is needed until an agent is funded. OAuth uses the authorization-code flow with PKCE and a single-use state (10-minute expiry). A provider account links to an existing account only by a **verified** email, and the session token comes back in a URL fragment, so it never reaches a server log.
- **Agents**: up to 4 per user. Each one gets an ed25519 keypair. The public key is its identity (the vault's `agent` field and the signer of every trade), and the secret is AES-256-GCM encrypted under `AGENT_MASTER_KEY`. Every event the agent records is signed by its key, and the API reports `verified` for each one.
- **Vault** (`onchain/programs/agent_vault`): one PDA per (owner wallet, agent key). The owner deposits SOL or USDC, sets the interval and cap, starts or pauses it, withdraws any token, and closes it. USDC is the vault's cash. The agent can only swap between assets the vault holds, with the vault's USDC on one side of every swap. Spending (buying with USDC, or converting SOL at the config price) needs an active vault, the interval elapsed and at most the cap per trade (hard ceiling: 1 USDC until the program is audited). Funds can never leave the vault except back to the owner, and the admin can pause all trading on a network (`set_paused`).
- **Run/pause and the interval live on-chain** (`configure`, signed in Phantom). The server mirrors that state when the app calls `POST /api/agents/:id/sync`.
- **Scheduler**: claims due agents with `FOR UPDATE SKIP LOCKED` plus a lease, so several replicas can run safely. Each wake calls `decide()` in `server/src/scheduler.rs` (today: buy `min(cap, affordable)`). That's where strategy logic goes.
- **Swaps**: on localnet/devnet the config is a mock config. `trade` moves SOL to the config PDA at an admin-set price (kept near the live SOL/USD price) and mints test USDC into the vault. `swap_mock` buys and sells a "mirror" token of any mainnet mint: the platform key co-signs the amount it priced from mainnet, and mock tokens are minted and burned. On mainnet the config is live: `wrap_sol` moves vault SOL into the vault's wrapped-SOL account and `swap_jupiter` routes a swap through Jupiter v6 with the vault signing. The program then checks that only the named source and destination changed, that the source dropped by at most `amount_in`, the destination rose by at least `min_out`, and no other vault account was in the route.
- **Gas**: each agent pays its own transaction fees from its owner's deposit. Its key refills from the vault's SOL with `refill_gas`: only below 0.005 SOL, at most 0.02 SOL, once an hour (a stolen agent key could take at most 0.48 SOL a day, as gas). Setup puts SOL in the vault for gas and starts the agent with 0.003 SOL; when a vault closes, the server returns the agent's leftover gas to the owner. New token accounts' rent also comes from the agent's gas.
- **Prices**: on mainnet the SOL price that caps SOL→USDC conversions is read from Pyth's SOL/USD account (`7UVimffxr9ow1uXYxsr4LHAcV58mLzhmwaeKvJ1pjLiE`), checked on-chain to be owned by Pyth's receiver, fully verified, and at most ten minutes old. Test networks use an admin-set price, which mock swaps need.
- **Platform key**: deploys and upgrades the program, holds the `set_paused` kill switch, and on test networks sets the mock price, co-signs mock swaps and pays mirror tokens' rent (test SOL). It pays no agent's fees.

## Copy trading

A second agent kind, `copy`, follows wallets with strong records. It runs with simulated money for now, so it builds evidence before real funds move.

- **Wallets** (`wallets.rs`, `market.rs`): up to 15 months of each tracked wallet's swaps, from Helius (`HELIUS_API_KEY`) or plain mainnet RPC. Both sources reduce each transaction to balance changes and share one swap classifier. SOL legs are valued at that day's SOL price (Binance, CoinGecko as a fallback).
- **Stats** (`analytics.rs`): 3-month, 6-month and 1-year PnL, return on capital, win rate, profit factor and worst drop, computed by the server, conservatively. **Full history** means the wallet is provably older than the period and every swap in it was read.
- **Rules** (`copytrade.rs`): ranking, number of leaders, weighting (equal, by rank or custom), minimum leader trade, sizing (fixed, % of leader, % of budget), caps, sell policy (proportional or flatten), slippage, fees and compounding. Each leader gets its own budget.
- **Strategies** (`strategy.rs`): sandboxed Rhai scripts from users, or Rust `Strategy` implementations from operators. See [docs/STRATEGIES.md](docs/STRATEGIES.md).
- **Backtest** (`backtest.rs`): walk-forward. It ranks with data up to a past date, copies forward to today, and compares with holding SOL.
- **Paper trading** (`paper.rs`): the poller finds leaders' new swaps, decides through the same code the backtest uses, fills at live Jupiter prices, and writes every decision (including skips) to a hash-chained ledger signed by the agent's key. See [docs/PROOF.md](docs/PROOF.md); `scripts/verify-ledger.mjs` checks an export offline.

- **Graduation** (`paper.rs` `promote`, `live.rs`): one agent moves paper → devnet → mainnet while stopped. On a chain the owner first creates a vault for the agent and funds it with USDC; on test networks the owner can buy test USDC with SOL (`buy_test_usdc`). The book restarts from the vault's USDC; rules, backtests and the ledger carry over, and a `promote` entry records the move. Mainnet needs `confirm_real_money`.
- **Live fills**: on a chain, each signal is decided exactly as on paper, then `live::execute` swaps in the vault: `swap_mock` at the live Jupiter price on test networks, a Jupiter route wrapped in `swap_jupiter` on mainnet. The vault's own limits (on, interval, cap, cash) are checked first, so a refused trade is logged as a skip with its reason. The book records the amounts that actually moved, and the ledger entry names the agent's transaction (`tx_signature`). Ledger entries are version 2: their hash also covers the network and that transaction.
- **Timed USDC buys on mainnet** convert vault SOL through Jupiter (`wrap_sol` + `swap_jupiter`), capped at the config's SOL price.

Not built yet: automatic discovery of new wallets (users add wallets to track), and a mainnet-fork test of `swap_jupiter` with real Jupiter routes (needs [surfpool](https://github.com/txtx/surfpool)).

## Run it locally

Requires Rust, Docker (or OrbStack), the Solana CLI (`brew install solana`) and Node 24 for the frontend.

```sh
./scripts/build-program.sh        # Anchor build in the official Docker image
./scripts/setup-keys.sh           # platform key + .env with a fresh AGENT_MASTER_KEY
docker compose up -d db           # Postgres on :5433
./scripts/localnet.sh             # validator on :8899 with the program preloaded (keep running)
cargo run --manifest-path server/Cargo.toml   # API on :8080 (from this folder, so .env is read)
```

On first start the server airdrops the platform key, creates the program config and the test USDC mint, and runs migrations.

After upgrading the program to a new account layout (vault v2 added `paused` and `total_usdc_spent`), restart `./scripts/localnet.sh`: it resets the ledger, and the server creates a fresh config. Close any localnet or devnet vaults made with the old program first.

### Program tests

```sh
./scripts/build-program.sh                         # builds agent_vault.so and the test-only fake Jupiter
cargo test --manifest-path onchain/tests-litesvm/Cargo.toml
# The backend's instruction builders against a running validator with the program loaded:
VAULT_TEST_RPC=http://127.0.0.1:8899 VAULT_TEST_ADMIN=onchain/keys/platform.json \
  cargo test --manifest-path server/Cargo.toml -- --ignored
```

End to end on a test network (a throwaway user in the local Postgres: create, fund a vault, promote, start, then a leader buy and sell):

```sh
VAULT_TEST_RPC=http://127.0.0.1:8899 cargo test --manifest-path server/Cargo.toml live_copy -- --ignored
cargo test --manifest-path server/Cargo.toml live_route -- --ignored   # read-only: a live Jupiter route for a vault
```

The LiteSVM tests load the built program and put a fake Jupiter (`onchain/test-programs/fake_jupiter`) at Jupiter's address. It plays honest and hostile routes: overspending, underpaying, paying from the wrong account, touching another vault account, a different program, someone else's key. Every hostile route must fail and leave the vault unchanged.

To run the server in a container too: `docker compose --profile server up --build`.

## Google and GitHub sign-in

The buttons appear once a provider's client id and secret are set in `.env`:

- **Google**: Google Cloud console → APIs & Services → Credentials → Create OAuth client ID (Web application). Authorized redirect URI: `http://localhost:8080/api/auth/google/callback`. Set `GOOGLE_CLIENT_ID` and `GOOGLE_CLIENT_SECRET`.
- **GitHub**: github.com/settings/developers → New OAuth App. Authorization callback URL: `http://localhost:8080/api/auth/github/callback`. Set `GITHUB_CLIENT_ID` and `GITHUB_CLIENT_SECRET`.

In production, set `PUBLIC_API_URL` and `FRONTEND_URL` to the real origins and register the matching callback URLs. `node scripts/oauth-smoke.ts` in the frontend repo tests the whole flow against a local mock provider.

## Networks: paper, devnet and mainnet side by side

One server runs every network at once; each agent lives on one. Paper needs no chain and is always on. A chain network is on when its RPC URL is set:

| Network | Settings | Money |
| --- | --- | --- |
| localnet | `LOCALNET_RPC_URL` (Docker sets it to the host's validator) | test |
| devnet | `DEVNET_RPC_URL=https://api.devnet.solana.com` | test |
| mainnet | `MAINNET_ENABLED=true`, `MAINNET_RPC_URL`, `MAINNET_PLATFORM_KEYPAIR` | real |

Each network can have its own `…_PLATFORM_KEYPAIR` (test networks fall back to `PLATFORM_KEYPAIR`; mainnet never does) and `…_PUBLIC_RPC_URL` for browsers. Users follow the app's guide at `/docs/agents`: paper, then devnet, then mainnet.

### Devnet

1. Fund the platform key with at least 2 devnet SOL at <https://faucet.solana.com> (`solana-keygen pubkey onchain/keys/platform.json`). The command-line faucet is usually rate limited; the script checks the balance first and stops before spending anything.
2. `./scripts/deploy-devnet.sh`: builds the program for sBPF v3 (devnet accepts no older bytecode since SIMD-0500; the Anchor 0.31 image builds only v0, so this uses the official Agave 4.4 build image), closes buffers left by failed attempts, deploys, and turns devnet on in `.env` next to localnet. Mainnet will need the same v3 build.
3. Restart the server. It creates devnet's config and test USDC mint, and keeps the test SOL price current.

In Phantom: Settings → Developer settings → Testnet mode → Solana Devnet.

### Mainnet

Mainnet stays off until `MAINNET_ENABLED=true`. Before turning it on:

1. **Audit** `onchain/programs/agent_vault`, especially `swap_jupiter`. The per-trade cap stays at 1 USDC (`MAX_USDC_PER_TRADE`) until then.
2. **Test `swap_jupiter` on a mainnet fork** with real routes ([surfpool](https://github.com/txtx/surfpool)): buys, sells and SOL conversions, checking the cap, `min_out`, and that funds never leave the vault.
3. **Deploy** with an upgrade authority held by a [Squads](https://squads.so) multisig, not a single key.
4. **Keep the mainnet platform key in a key manager** (AWS KMS or similar), not a file. It pays agents' fees and administers the config: price updates and the `set_paused` kill switch. It can never move vault funds.
5. **Use a paid RPC** (Helius) for `MAINNET_RPC_URL`; the public endpoint rate-limits.
6. **Fund the platform key a little**: it pays only for the deploy, upgrades and the pause switch. Agents pay their own fees from owners' deposits, and SOL prices come from Pyth.
7. Set `MAINNET_ENABLED=true` for a small group first. On start the server creates mainnet's live config around real USDC (`init_live_config`). To stop all agent trading at once, pause the network (`Chain::set_paused`).

## API

| Method | Path | |
|---|---|---|
| GET | `/api/config` | cluster, RPC URL, program id, test USDC mint, limits |
| POST | `/api/auth/signup`, `/api/auth/login`, `/api/auth/logout` | bearer session tokens |
| GET | `/api/auth/{google,github}/start`, `…/callback` | OAuth redirects, ending at `{FRONTEND_URL}/auth/callback` |
| GET | `/api/me` | |
| GET, POST | `/api/agents` | list; create (limit 4) |
| GET, PATCH, DELETE | `/api/agents/:id` | delete is refused while a vault is open |
| POST | `/api/agents/:id/sync` | `{ owner_wallet? }`; mirrors the on-chain vault |
| GET | `/api/agents/:id/events` | latest 50, each with its agent signature and `verified` |
| GET | `/api/leaderboard?window=&full=&rank=&min_trades=&min_win_rate=&q=&page=&per_page=` | ranked wallets, paginated |
| POST | `/api/wallets` · GET `/api/wallets/:address?page=` · POST `…/sync` | track a wallet; stats + paginated swaps; re-read |
| GET | `/api/copy/defaults` · POST `/api/copy/check-script` | presets, strategies; dry-run a script |
| PUT | `/api/agents/:id/copy` | save copy rules (validated; locked while running) |
| POST, GET | `/api/agents/:id/backtest` | run / latest walk-forward backtest |
| GET, POST | `/api/agents/:id/paper`, `…/paper/start`, `…/paper/stop`, `…/paper/reset` | paper trading |
| GET | `/api/agents/:id/ledger?page=`, `…/ledger/verify`, `…/ledger/export` | the signed ledger |
| POST | `/api/agents/:id/promote` | `{network, owner_wallet?, confirm_real_money?}`: move a stopped copy agent to paper or a funded vault's network |

## Moving to AWS

The pieces map directly onto managed services:

- **Server**: the `server/Dockerfile` image on ECS Fargate (or App Runner) behind an ALB. The scheduler is replica-safe.
- **Postgres**: RDS or Aurora PostgreSQL. Migrations run on boot.
- **Secrets**: `AGENT_MASTER_KEY` and the platform keypair in Secrets Manager. For production, move agent-key encryption to KMS envelope encryption. Better still, sign with KMS-held keys so the server never holds plaintext.
- **RPC**: a paid Solana RPC provider instead of the public endpoints.
- **Frontend**: the static build on S3 and CloudFront.

## Layout

```
onchain/      Anchor workspace (programs/agent_vault), lockfile pinned for the SBF toolchain
              tests-litesvm/ (program tests), test-programs/fake_jupiter (test-only)
server/       axum API, scheduler, migrations, Dockerfile
idl/          generated IDL
scripts/      build-program, localnet, setup-keys, deploy-devnet, verify-ledger
docs/         STRATEGIES.md (custom code), PROOF.md (how results can be checked)
```
