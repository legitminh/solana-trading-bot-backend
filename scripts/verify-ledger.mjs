#!/usr/bin/env node
// Verifies an exported Tallyhand paper ledger without trusting the server:
// recomputes every hash, checks the chain, and checks each ed25519 signature
// against the agent's public key. No dependencies; Node 18+.
//   node scripts/verify-ledger.mjs tallyhand-ledger.json
import { readFileSync } from 'node:fs';
import { createHash, createPublicKey, verify } from 'node:crypto';

const ALPHABET = '123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz';
function b58decode(s) {
  let n = 0n;
  for (const c of s) {
    const i = ALPHABET.indexOf(c);
    if (i < 0) throw new Error(`not base58: ${s}`);
    n = n * 58n + BigInt(i);
  }
  const bytes = [];
  while (n > 0n) { bytes.unshift(Number(n % 256n)); n /= 256n; }
  for (const c of s) { if (c === '1') bytes.unshift(0); else break; }
  return Buffer.from(bytes);
}

const num = (v) => (v == null ? '' : v.toFixed(9));
const canonical = (agent, e) =>
  [e.seq, agent, Date.parse(e.ts), e.kind, e.leader ?? '', e.leader_signature ?? '', e.mint ?? '', num(e.token_amount), num(e.usd), num(e.fee_usd),
    num(e.price_usd), e.price_source ?? '', e.note ?? '', e.prev_hash].join('|');

const file = process.argv[2];
if (!file) { console.error('usage: node verify-ledger.mjs <export.json>'); process.exit(2); }
const doc = JSON.parse(readFileSync(file, 'utf8'));
const key = createPublicKey({ key: { kty: 'OKP', crv: 'Ed25519', x: b58decode(doc.agent_pubkey).toString('base64url') }, format: 'jwk' });

let prev = doc.genesis_prev_hash;
let realized = 0;
for (const [i, e] of doc.entries.entries()) {
  const fail = (why) => { console.error(`✗ entry ${e.seq}: ${why}`); process.exit(1); };
  if (e.seq !== i + 1) fail('sequence gap');
  if (e.prev_hash !== prev) fail('chain broken');
  const hash = createHash('sha256').update(canonical(doc.agent_id, e)).digest('hex');
  if (hash !== e.hash) fail('contents changed after signing');
  if (!verify(null, Buffer.from(e.hash), key, b58decode(e.agent_signature))) fail('signature does not match the agent key');
  const m = e.kind === 'sell' && /realized \$(-?[\d.]+)/.exec(e.note ?? '');
  if (m) realized += Number(m[1]);
  prev = e.hash;
}
const counts = doc.entries.reduce((c, e) => ((c[e.kind] = (c[e.kind] ?? 0) + 1), c), {});
console.log(`✓ ${doc.entries.length} entries verified for agent ${doc.agent_pubkey}`);
console.log(`  ${JSON.stringify(counts)} · realized ${realized >= 0 ? '+' : ''}$${realized.toFixed(2)} · head ${prev}`);
