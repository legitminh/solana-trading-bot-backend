# Proof of profit: what Tallyhand shows, and how to check it

No backtest or track record guarantees future profit. What Tallyhand can do is
make its evidence honest, hard to fake, and checkable by someone who doesn't
trust it. There are three layers.

## 1. Wallet performance is computed, not quoted

The server reads each wallet's own swaps (Helius, or plain RPC) and computes
PnL itself (`server/src/analytics.rs`), so every number traces back to on-chain
transactions listed on the wallet's page.

- Average-cost basis per token, built from the wallet's full fetched history.
- **Window PnL counts only the window.** Positions held into it are re-valued at
  its start, so a 6-month PnL excludes gains made before those 6 months.
- **Conservative choices:** selling tokens that were never bought (airdrops,
  transfers in) earns no profit, and open positions with no current price are
  valued at zero.
- **Full history.** A wallet "has full history" for a period only when the
  server can prove it existed before the period began (an age probe) *and* it
  holds every swap since then. With **require full history** on, a 4-month-old
  wallet is left out of the 6-month ranking instead of being ranked on 4 months.

## 2. The backtest is walk-forward

Ranking today's best wallets and replaying their past always looks great,
because the ranking already knows the answer. Tallyhand's test
(`server/src/backtest.rs`):

1. Picks a cutoff, e.g. 90 days ago.
2. Ranks wallets with your rules using **only data up to the cutoff**,
   prices included.
3. Copies the chosen wallets from the cutoff to today through the same code the
   live agent uses, at each leader's price plus your slippage and fees.
4. Compares with **holding SOL** over the same days, and shows the result even when
   copying loses.

It also reports the floor case (open positions at zero), the worst drop, every
skipped signal with its reason, and each leader's contribution. Your hand-picked
wallets are replayed separately and labelled as hindsight.

**Known limits:** only wallets tracked by this server are candidates
(survivorship bias if they were added because they did well recently). Fills
assume the leader's price plus slippage; real fills come later. Historical
prices for unpriced tokens use the last trade seen by any tracked wallet.

## 3. Paper and live trading leave one signed, chained record

A paper agent copies leaders' **live** trades with simulated money at the
current Jupiter price. Promoted to devnet or mainnet, the same agent keeps the
same ledger and adds its own on-chain transaction to every fill. Every
decision, including each skip and each promotion, is appended to the ledger:

```
v1        = seq|agent_id|ts_ms|kind|leader|leader_signature|mint|token_amount|usd|fee_usd|price_usd|price_source|note|prev_hash
            (numbers with 9 decimals, empty when absent)
canonical = v1                              for version 1 entries (written before networks)
canonical = v1|network|tx_signature         for version 2 entries (network is paper, localnet, devnet or mainnet)
hash      = hex(sha256(canonical))
signature = ed25519(agent private key, hash as UTF-8), base58
```

Each entry contains the previous entry's hash, so editing, deleting or
reordering any entry breaks every hash after it. Each hash is signed by the
agent's own key, whose public key is shown on the agent page. Each copied trade
names the leader's on-chain transaction (`leader_signature`), so anyone can
confirm the leader really traded at that time. A fill on devnet or mainnet
also names the agent's own transaction (`tx_signature`), so anyone can confirm
the copy happened, at what size, and in which vault.

The first entry records the rules (`rules sha256 …`) and the leaders, so the
agent can't quietly swap rules midway.

### Verify it yourself

Download the ledger from the agent's **Ledger** page, then:

```sh
node scripts/verify-ledger.mjs tallyhand-ledger-myagent.json
# ✓ 214 entries verified for agent 7xKq…
#   {"start":1,"buy":61,"sell":58,"skip":94} · realized +$142.17 · head 9f3c…
```

The script has no dependencies and doesn't contact the server. To pin the
record in time, publish the head hash (the last entry's `hash`) somewhere public,
such as a tweet or a Solana memo transaction. Anything later can extend that
record but cannot rewrite it.

**What this does not prove:** paper fills are simulated. Live trading will
fill later and at different prices, and the operator controls the server
clock. It proves the record was not edited after the fact. It does not prove
how the record will perform from here.
