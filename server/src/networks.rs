//! The networks one server runs at once. Every agent lives on one of them:
//! `paper` (simulated money, no chain), `localnet`, `devnet` or `mainnet`.
//!
//! Each chain network has its own RPC endpoint and platform key, read from
//! `{LOCALNET,DEVNET,MAINNET}_RPC_URL`, `..._PLATFORM_KEYPAIR` and
//! `..._PUBLIC_RPC_URL`. A network without an RPC URL is off. Test networks
//! fall back to `PLATFORM_KEYPAIR`; mainnet needs its own key and
//! `MAINNET_ENABLED=true`, because its fees and funds are real.
//!
//! The older single-network settings (`SOLANA_CLUSTER`, `SOLANA_RPC_URL`,
//! `PUBLIC_SOLANA_RPC_URL`) still configure the network they name.

use crate::chain::Chain;
use crate::error::{ApiError, ApiResult};
use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use solana_sdk::pubkey::Pubkey;
use solana_sdk::signature::{read_keypair_file, Keypair};
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Network {
    Paper,
    Localnet,
    Devnet,
    Mainnet,
}

impl Network {
    pub const CHAINS: [Network; 3] = [Network::Localnet, Network::Devnet, Network::Mainnet];

    pub fn as_str(self) -> &'static str {
        match self {
            Network::Paper => "paper",
            Network::Localnet => "localnet",
            Network::Devnet => "devnet",
            Network::Mainnet => "mainnet",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "paper" => Some(Network::Paper),
            "localnet" => Some(Network::Localnet),
            "devnet" => Some(Network::Devnet),
            "mainnet" | "mainnet-beta" => Some(Network::Mainnet),
            _ => None,
        }
    }

    /// Solana's cluster name, as wallets and explorers spell it.
    pub fn cluster(self) -> &'static str {
        match self {
            Network::Mainnet => "mainnet-beta",
            n => n.as_str(),
        }
    }

    pub fn real_money(self) -> bool {
        self == Network::Mainnet
    }

    fn env_prefix(self) -> &'static str {
        match self {
            Network::Paper => "PAPER",
            Network::Localnet => "LOCALNET",
            Network::Devnet => "DEVNET",
            Network::Mainnet => "MAINNET",
        }
    }
}

/// One chain network the server is connected to.
pub struct Net {
    pub network: Network,
    pub chain: Chain,
    pub rpc_url: String,
    /// What browsers should use, when it differs from the server's RPC.
    pub public_rpc_url: String,
    /// Pays agents' transaction fees and administers this network's program config.
    pub platform: Keypair,
}

pub struct Networks {
    nets: BTreeMap<Network, Arc<Net>>,
    /// Where agents made before multi-network support live, and the network
    /// the older single-network fields of /api/config describe.
    pub default: Option<Network>,
}

impl Networks {
    pub fn from_env(program_id: Pubkey) -> Result<Self> {
        let var = |k: &str| std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let legacy = Network::parse(&var("SOLANA_CLUSTER").unwrap_or_else(|| "localnet".into()))
            .ok_or_else(|| anyhow!("SOLANA_CLUSTER is localnet, devnet or mainnet-beta"))?;
        let mainnet_enabled = var("MAINNET_ENABLED").is_some_and(|v| v == "true" || v == "1");

        let mut nets = BTreeMap::new();
        for n in Network::CHAINS {
            let p = n.env_prefix();
            let rpc = var(&format!("{p}_RPC_URL")).or_else(|| {
                (n == legacy).then(|| var("SOLANA_RPC_URL").unwrap_or_else(|| "http://127.0.0.1:8899".into()))
            });
            let Some(rpc_url) = rpc else { continue };
            if n == Network::Mainnet && !mainnet_enabled {
                tracing::warn!("mainnet is configured but MAINNET_ENABLED is not true; it stays off");
                continue;
            }
            let key_path = match var(&format!("{p}_PLATFORM_KEYPAIR")) {
                Some(k) => k,
                None if n == Network::Mainnet => bail!("mainnet needs its own MAINNET_PLATFORM_KEYPAIR"),
                None => var("PLATFORM_KEYPAIR").ok_or_else(|| anyhow!("{p}_PLATFORM_KEYPAIR or PLATFORM_KEYPAIR is not set"))?,
            };
            let platform = read_keypair_file(&key_path).map_err(|e| anyhow!("reading {p} platform key {key_path}: {e}"))?;
            let public_rpc_url = var(&format!("{p}_PUBLIC_RPC_URL"))
                .or_else(|| (n == legacy).then(|| var("PUBLIC_SOLANA_RPC_URL")).flatten())
                .unwrap_or_else(|| rpc_url.clone());
            let chain = Chain::new(&rpc_url, program_id);
            nets.insert(n, Arc::new(Net { network: n, chain, rpc_url, public_rpc_url, platform }));
        }
        let default = if nets.contains_key(&legacy) { Some(legacy) } else { nets.keys().next().copied() };
        Ok(Self { nets, default })
    }

    pub fn get(&self, n: Network) -> Option<&Arc<Net>> {
        self.nets.get(&n)
    }

    pub fn iter(&self) -> impl Iterator<Item = &Arc<Net>> {
        self.nets.values()
    }

    /// The chain an agent's `network` column names, or a 400 when it has none here.
    pub fn for_agent(&self, network: &str) -> ApiResult<&Arc<Net>> {
        match Network::parse(network) {
            Some(Network::Paper) => Err(ApiError::BadRequest("paper agents have no vault".into())),
            Some(n) => self.get(n).ok_or_else(|| ApiError::BadRequest(format!("{} is not enabled on this server", n.as_str()))),
            None => Err(ApiError::BadRequest(format!("unknown network {network}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use solana_sdk::signature::{write_keypair_file, Signer};

    // One test: the environment is process-wide, and no other test reads these names.
    #[test]
    fn reads_each_network_and_keeps_mainnet_off_without_its_own_switch_and_key() {
        let dir = std::env::temp_dir().join(format!("nets-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let key = Keypair::new();
        let path = dir.join("platform.json");
        write_keypair_file(&key, &path).unwrap();
        let program = Pubkey::new_unique();
        let set = |k: &str, v: &str| std::env::set_var(k, v);
        let unset = |k: &str| std::env::remove_var(k);
        for k in ["SOLANA_CLUSTER", "SOLANA_RPC_URL", "PUBLIC_SOLANA_RPC_URL", "LOCALNET_RPC_URL", "DEVNET_RPC_URL", "DEVNET_PUBLIC_RPC_URL",
            "MAINNET_RPC_URL", "MAINNET_ENABLED", "MAINNET_PLATFORM_KEYPAIR", "LOCALNET_PLATFORM_KEYPAIR", "DEVNET_PLATFORM_KEYPAIR"] {
            unset(k);
        }
        set("PLATFORM_KEYPAIR", path.to_str().unwrap());

        // Older single-network settings still configure the network they name.
        set("SOLANA_CLUSTER", "devnet");
        set("SOLANA_RPC_URL", "https://devnet.example");
        let n = Networks::from_env(program).unwrap();
        assert_eq!(n.iter().map(|x| x.network).collect::<Vec<_>>(), vec![Network::Devnet]);
        assert_eq!(n.default, Some(Network::Devnet));
        assert_eq!(n.get(Network::Devnet).unwrap().platform.pubkey(), key.pubkey());

        // Several networks at once; per-network public RPC; mainnet off without MAINNET_ENABLED.
        set("LOCALNET_RPC_URL", "http://127.0.0.1:8899");
        set("DEVNET_PUBLIC_RPC_URL", "https://public.example");
        set("MAINNET_RPC_URL", "https://mainnet.example");
        let n = Networks::from_env(program).unwrap();
        assert_eq!(n.iter().map(|x| x.network).collect::<Vec<_>>(), vec![Network::Localnet, Network::Devnet]);
        assert_eq!(n.get(Network::Devnet).unwrap().public_rpc_url, "https://public.example");
        assert!(n.for_agent("paper").is_err() && n.for_agent("mainnet").is_err() && n.for_agent("localnet").is_ok());

        // Enabled mainnet refuses to borrow the test networks' platform key.
        set("MAINNET_ENABLED", "true");
        assert!(Networks::from_env(program).is_err());
        let main_key = Keypair::new();
        let main_path = dir.join("mainnet.json");
        write_keypair_file(&main_key, &main_path).unwrap();
        set("MAINNET_PLATFORM_KEYPAIR", main_path.to_str().unwrap());
        let n = Networks::from_env(program).unwrap();
        assert_eq!(n.get(Network::Mainnet).unwrap().platform.pubkey(), main_key.pubkey());
        assert_eq!(Network::Mainnet.cluster(), "mainnet-beta");
        assert_eq!(Network::parse("mainnet-beta"), Some(Network::Mainnet));
        std::fs::remove_dir_all(&dir).ok();
    }
}
