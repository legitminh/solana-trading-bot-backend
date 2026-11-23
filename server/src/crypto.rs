//! Agent identity keys: generation, encryption at rest, and signed event records.

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use anyhow::{anyhow, Result};
use rand::RngCore;
use solana_sdk::signature::{Keypair, Signer};

pub struct SealedKey {
    pub pubkey: String,
    pub ciphertext: Vec<u8>,
    pub nonce: Vec<u8>,
}

pub fn new_agent_key(master: &[u8; 32]) -> Result<SealedKey> {
    let keypair = Keypair::new();
    let mut nonce = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut nonce);
    let cipher = Aes256Gcm::new(master.into());
    let ciphertext = cipher
        .encrypt(Nonce::from_slice(&nonce), keypair.to_bytes().as_ref())
        .map_err(|_| anyhow!("encrypting agent key"))?;
    Ok(SealedKey { pubkey: keypair.pubkey().to_string(), ciphertext, nonce: nonce.to_vec() })
}

pub fn open_agent_key(master: &[u8; 32], ciphertext: &[u8], nonce: &[u8]) -> Result<Keypair> {
    let cipher = Aes256Gcm::new(master.into());
    let bytes = cipher
        .decrypt(Nonce::from_slice(nonce), ciphertext)
        .map_err(|_| anyhow!("decrypting agent key"))?;
    Keypair::try_from(bytes.as_slice()).map_err(|e| anyhow!("agent key: {e}"))
}

/// The canonical message an agent signs for every event it records.
pub fn event_message(agent_id: &uuid::Uuid, kind: &str, message: &str, tx: Option<&str>, ts: i64) -> String {
    format!("{agent_id}|{kind}|{message}|{}|{ts}", tx.unwrap_or(""))
}

pub fn random_token() -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    bs58::encode(bytes).into_string()
}

pub fn hash_token(token: &str) -> Vec<u8> {
    use sha2::{Digest, Sha256};
    Sha256::digest(token.as_bytes()).to_vec()
}
