//! The vault program run in LiteSVM from its built .so. On a "live" network a fake
//! Jupiter sits at Jupiter's address and plays both honest and hostile routes;
//! every hostile one must fail and leave the vault unchanged.

use agent_vault::{accounts, instruction, VaultError, JUPITER_PROGRAM_ID, NATIVE_MINT, PYTH_RECEIVER_ID, SOL_USD_FEED_ID};
use anchor_lang::error::ERROR_CODE_OFFSET;
use anchor_lang::prelude::Pubkey;
use anchor_lang::solana_program::clock::Clock;
use anchor_lang::solana_program::instruction::{AccountMeta, Instruction, InstructionError};
use anchor_lang::solana_program::program_pack::Pack;
use anchor_lang::solana_program::{system_instruction, system_program};
use anchor_lang::{InstructionData, ToAccountMetas};
use litesvm::LiteSVM;
use solana_keypair::Keypair;
use solana_signer::Signer;
use solana_transaction::Transaction;
use solana_transaction_error::TransactionError;

const DEPLOY: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../target/deploy");
const ATA_PROGRAM: Pubkey = anchor_lang::pubkey!("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");
const PRICE: u64 = 150_000_000; // $150 per SOL
const CAP: u64 = 1_000_000; // 1 USDC

struct Env {
    svm: LiteSVM,
    admin: Keypair,
    owner: Keypair,
    agent: Keypair,
    usdc: Pubkey,
    vault: Pubkey,
    vault_usdc: Pubkey,
}

fn pda(seeds: &[&[u8]], program: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(seeds, program).0
}
fn config() -> Pubkey {
    pda(&[b"config"], &agent_vault::ID)
}
fn ata(owner: &Pubkey, mint: &Pubkey) -> Pubkey {
    pda(&[owner.as_ref(), spl_token::ID.as_ref(), mint.as_ref()], &ATA_PROGRAM)
}
fn create_ata(payer: &Pubkey, owner: &Pubkey, mint: &Pubkey) -> Instruction {
    Instruction {
        program_id: ATA_PROGRAM,
        accounts: vec![
            AccountMeta::new(*payer, true),
            AccountMeta::new(ata(owner, mint), false),
            AccountMeta::new_readonly(*owner, false),
            AccountMeta::new_readonly(*mint, false),
            AccountMeta::new_readonly(system_program::ID, false),
            AccountMeta::new_readonly(spl_token::ID, false),
        ],
        data: vec![1], // CreateIdempotent
    }
}

impl Env {
    fn send(&mut self, ixs: &[Instruction], signers: &[&Keypair]) -> Result<(), Option<u32>> {
        self.svm.expire_blockhash();
        let tx = Transaction::new_signed_with_payer(ixs, Some(&signers[0].pubkey()), signers, self.svm.latest_blockhash());
        match self.svm.send_transaction(tx) {
            Ok(_) => Ok(()),
            Err(e) => Err(match e.err {
                TransactionError::InstructionError(_, InstructionError::Custom(code)) => Some(code),
                other => {
                    eprintln!("non-program error: {other:?}\n{}", e.meta.logs.join("\n"));
                    None
                }
            }),
        }
    }

    fn ok(&mut self, ixs: &[Instruction], signers: &[&Keypair]) {
        self.svm.expire_blockhash();
        let tx = Transaction::new_signed_with_payer(ixs, Some(&signers[0].pubkey()), signers, self.svm.latest_blockhash());
        if let Err(e) = self.svm.send_transaction(tx) {
            panic!("transaction failed: {:?}\n{}", e.err, e.meta.logs.join("\n"));
        }
    }

    fn fails_with(&mut self, ixs: &[Instruction], signers: &[&Keypair], err: VaultError) {
        assert_eq!(self.send(ixs, signers), Err(Some(ERROR_CODE_OFFSET + err as u32)), "expected {err:?}");
    }

    fn balance(&self, token_account: &Pubkey) -> u64 {
        self.svm.get_account(token_account).map_or(0, |a| spl_token::state::Account::unpack(&a.data).unwrap().amount)
    }

    fn vault_state(&self) -> agent_vault::Vault {
        let a = self.svm.get_account(&self.vault).unwrap();
        anchor_lang::AccountDeserialize::try_deserialize(&mut a.data.as_slice()).unwrap()
    }

    fn advance(&mut self, secs: i64) {
        let mut clock: Clock = self.svm.get_sysvar();
        clock.unix_timestamp += secs;
        self.svm.set_sysvar(&clock);
    }

    fn new_mint(&mut self, decimals: u8) -> Pubkey {
        let mint = Keypair::new();
        let rent = self.svm.minimum_balance_for_rent_exemption(spl_token::state::Mint::LEN);
        let admin = self.admin.pubkey();
        let ixs = [
            system_instruction::create_account(&admin, &mint.pubkey(), rent, spl_token::state::Mint::LEN as u64, &spl_token::ID),
            spl_token::instruction::initialize_mint2(&spl_token::ID, &mint.pubkey(), &admin, None, decimals).unwrap(),
        ];
        let admin_kp = self.admin.insecure_clone();
        self.ok(&ixs, &[&admin_kp, &mint]);
        mint.pubkey()
    }

    fn mint_to(&mut self, mint: &Pubkey, owner: &Pubkey, amount: u64) -> Pubkey {
        let admin = self.admin.insecure_clone();
        let to = ata(owner, mint);
        let ixs = [create_ata(&admin.pubkey(), owner, mint), spl_token::instruction::mint_to(&spl_token::ID, mint, &to, &admin.pubkey(), &[], amount).unwrap()];
        self.ok(&ixs, &[&admin]);
        to
    }

    fn configure(&mut self, active: bool) {
        let owner = self.owner.insecure_clone();
        let ix = Instruction {
            program_id: agent_vault::ID,
            accounts: accounts::OwnerVault { owner: owner.pubkey(), vault: self.vault }.to_account_metas(None),
            data: instruction::Configure { interval_secs: 60, max_usdc_per_trade: CAP, active }.data(),
        };
        self.ok(&[ix], &[&owner]);
    }

    fn set_paused(&mut self, paused: bool) {
        let admin = self.admin.insecure_clone();
        let ix = Instruction {
            program_id: agent_vault::ID,
            accounts: accounts::AdminOnly { admin: admin.pubkey(), config: config() }.to_account_metas(None),
            data: instruction::SetPaused { paused }.data(),
        };
        self.ok(&[ix], &[&admin]);
    }
}

/// Writes a Pyth `PriceUpdateV2` account: `price` × 10^`expo` USD per SOL, published at `published`.
fn set_price(svm: &mut LiteSVM, key: Pubkey, owner: Pubkey, full: bool, feed: [u8; 32], price: i64, expo: i32, published: i64) {
    let mut d = anchor_lang::solana_program::hash::hash(b"account:PriceUpdateV2").to_bytes()[..8].to_vec();
    d.extend_from_slice(&[7u8; 32]); // write authority
    if full { d.push(1) } else { d.extend_from_slice(&[0, 3]) }
    d.extend_from_slice(&feed);
    d.extend_from_slice(&price.to_le_bytes());
    d.extend_from_slice(&1_000u64.to_le_bytes()); // confidence
    d.extend_from_slice(&expo.to_le_bytes());
    d.extend_from_slice(&published.to_le_bytes());
    d.extend_from_slice(&published.to_le_bytes()); // previous publish time
    d.extend_from_slice(&price.to_le_bytes()); // ema price
    d.extend_from_slice(&1_000u64.to_le_bytes()); // ema confidence
    d.extend_from_slice(&1u64.to_le_bytes()); // posted slot
    svm.set_account(key, solana_account::Account { lamports: 10_000_000, data: d, owner, executable: false, rent_epoch: 0 }).unwrap();
}

/// A network with the program and fake Jupiter loaded, a config, and an active
/// vault holding 2 SOL. `live` uses a real (test-created) USDC mint and Jupiter;
/// otherwise the mock USDC mint and mock swaps.
fn setup(live: bool) -> Env {
    let mut svm = LiteSVM::new();
    svm.add_program_from_file(agent_vault::ID, format!("{DEPLOY}/agent_vault.so")).expect("build the program first: scripts/build-program.sh");
    svm.add_program_from_file(JUPITER_PROGRAM_ID, format!("{DEPLOY}/fake_jupiter.so")).expect("build test-programs/fake_jupiter first");
    let (admin, owner, agent) = (Keypair::new(), Keypair::new(), Keypair::new());
    for k in [&admin, &owner] {
        svm.airdrop(&k.pubkey(), 100_000_000_000).unwrap();
    }
    if svm.get_account(&NATIVE_MINT).is_none() {
        let mut data = vec![0u8; spl_token::state::Mint::LEN];
        spl_token::state::Mint { decimals: 9, is_initialized: true, ..Default::default() }.pack_into_slice(&mut data);
        svm.set_account(NATIVE_MINT, solana_account::Account { lamports: 1_461_600, data, owner: spl_token::ID, executable: false, rent_epoch: 0 }).unwrap();
    }
    // A real chain's clock: 0 would read as "never" for the vault's last-trade and last-refill times.
    let mut clock: Clock = svm.get_sysvar();
    clock.unix_timestamp = 1_765_000_000;
    svm.set_sysvar(&clock);
    let mut env = Env { svm, admin, owner, agent, usdc: Pubkey::default(), vault: Pubkey::default(), vault_usdc: Pubkey::default() };
    let admin = env.admin.insecure_clone();

    env.usdc = if live {
        let usdc = env.new_mint(6);
        let ix = Instruction {
            program_id: agent_vault::ID,
            accounts: accounts::InitLiveConfig { admin: admin.pubkey(), config: config(), usdc_mint: usdc, system_program: system_program::ID }.to_account_metas(None),
            data: instruction::InitLiveConfig { price_usdc_per_sol: PRICE }.data(),
        };
        env.ok(&[ix], &[&admin]);
        usdc
    } else {
        let mock = pda(&[b"mock_usdc"], &agent_vault::ID);
        let ix = Instruction {
            program_id: agent_vault::ID,
            accounts: accounts::InitConfig { admin: admin.pubkey(), config: config(), mock_usdc: mock, token_program: spl_token::ID, system_program: system_program::ID }.to_account_metas(None),
            data: instruction::InitConfig { price_usdc_per_sol: PRICE }.data(),
        };
        env.ok(&[ix], &[&admin]);
        mock
    };

    let owner = env.owner.insecure_clone();
    let agent = env.agent.pubkey();
    env.vault = pda(&[b"vault", owner.pubkey().as_ref(), agent.as_ref()], &agent_vault::ID);
    env.vault_usdc = ata(&env.vault, &env.usdc);
    let create = Instruction {
        program_id: agent_vault::ID,
        accounts: accounts::CreateVault {
            owner: owner.pubkey(), agent, config: config(), usdc_mint: env.usdc, vault: env.vault, vault_usdc: env.vault_usdc,
            token_program: spl_token::ID, associated_token_program: ATA_PROGRAM, system_program: system_program::ID,
        }.to_account_metas(None),
        data: instruction::CreateVault { interval_secs: 60, max_usdc_per_trade: CAP }.data(),
    };
    let deposit = Instruction {
        program_id: agent_vault::ID,
        accounts: accounts::Deposit { owner: owner.pubkey(), vault: env.vault, system_program: system_program::ID }.to_account_metas(None),
        data: instruction::Deposit { lamports: 2_000_000_000 }.data(),
    };
    env.ok(&[create, deposit], &[&owner]);
    env.configure(true);
    env
}

// ---------------------------------------------------------------- test networks

fn mock_trade(env: &Env, usdc_amount: u64) -> Instruction {
    Instruction {
        program_id: agent_vault::ID,
        accounts: accounts::Trade { agent: env.agent.pubkey(), vault: env.vault, config: config(), usdc_mint: env.usdc, vault_usdc: env.vault_usdc, token_program: spl_token::ID }.to_account_metas(None),
        data: instruction::Trade { usdc_amount }.data(),
    }
}

fn swap_mock(env: &Env, admin: &Pubkey, side: u8, mainnet_mint: Pubkey, amount_in: u64, amount_out: u64) -> Instruction {
    let mirror = pda(&[b"mirror", mainnet_mint.as_ref()], &agent_vault::ID);
    Instruction {
        program_id: agent_vault::ID,
        accounts: accounts::SwapMock {
            agent: env.agent.pubkey(), admin: *admin, vault: env.vault, config: config(), usdc_mint: env.usdc, vault_usdc: env.vault_usdc,
            mirror_mint: mirror, vault_mirror: ata(&env.vault, &mirror),
            token_program: spl_token::ID, associated_token_program: ATA_PROGRAM, system_program: system_program::ID,
        }.to_account_metas(None),
        data: instruction::SwapMock { side, mainnet_mint, decimals: 6, amount_in, amount_out }.data(),
    }
}

#[test]
fn mock_trade_respects_cap_interval_and_pause() {
    let mut env = setup(false);
    let (admin, agent) = (env.admin.insecure_clone(), env.agent.insecure_clone());
    env.ok(&[mock_trade(&env, CAP)], &[&admin, &agent]);
    assert_eq!(env.balance(&env.vault_usdc), CAP);
    env.advance(60);
    env.fails_with(&[mock_trade(&env, CAP + 1)], &[&admin, &agent], VaultError::OverTradeCap);
    env.ok(&[mock_trade(&env, CAP)], &[&admin, &agent]);
    env.fails_with(&[mock_trade(&env, CAP)], &[&admin, &agent], VaultError::TooSoon);
    env.advance(60);
    env.set_paused(true);
    env.fails_with(&[mock_trade(&env, CAP)], &[&admin, &agent], VaultError::TradingPaused);
    env.set_paused(false);
    env.configure(false);
    env.fails_with(&[mock_trade(&env, CAP)], &[&admin, &agent], VaultError::VaultInactive);
}

#[test]
fn mock_swaps_buy_and_sell_mirror_tokens_with_the_admin_price() {
    let mut env = setup(false);
    let (admin, agent) = (env.admin.insecure_clone(), env.agent.insecure_clone());
    env.ok(&[mock_trade(&env, CAP)], &[&admin, &agent]);
    env.advance(60);
    let bonk = Pubkey::new_unique();
    let mirror = ata(&env.vault, &pda(&[b"mirror", bonk.as_ref()], &agent_vault::ID));

    // Buy: 0.5 USDC of mock USDC burned, 12_345 mirror units minted.
    env.ok(&[swap_mock(&env, &admin.pubkey(), 0, bonk, 500_000, 12_345)], &[&admin, &agent]);
    assert_eq!((env.balance(&env.vault_usdc), env.balance(&mirror)), (500_000, 12_345));

    // Sells are not capped or spaced; they pay out mock USDC.
    env.ok(&[swap_mock(&env, &admin.pubkey(), 1, bonk, 12_345, 2_000_000)], &[&admin, &agent]);
    assert_eq!((env.balance(&env.vault_usdc), env.balance(&mirror)), (2_500_000, 0));
    let v = env.vault_state();
    assert_eq!((v.trades, v.total_usdc_spent), (3, 500_000));

    // Buys are capped and spaced out.
    env.advance(60);
    env.fails_with(&[swap_mock(&env, &admin.pubkey(), 0, bonk, CAP + 1, 1)], &[&admin, &agent], VaultError::OverTradeCap);
    env.ok(&[swap_mock(&env, &admin.pubkey(), 0, bonk, CAP, 1)], &[&admin, &agent]);
    env.fails_with(&[swap_mock(&env, &admin.pubkey(), 0, bonk, CAP, 1)], &[&admin, &agent], VaultError::TooSoon);

    // Only the config admin may vouch for a price.
    let stranger = Keypair::new();
    env.svm.airdrop(&stranger.pubkey(), 10_000_000_000).unwrap();
    env.advance(60);
    assert!(env.send(&[swap_mock(&env, &stranger.pubkey(), 0, bonk, 1, 1_000_000_000)], &[&stranger, &agent]).is_err());
}

#[test]
fn owners_buy_test_usdc_on_test_networks_only() {
    let buy = |env: &Env, who: &Pubkey, lamports: u64| Instruction {
        program_id: agent_vault::ID,
        accounts: accounts::BuyTestUsdc {
            owner: *who, vault: env.vault, config: config(), usdc_mint: env.usdc, vault_usdc: env.vault_usdc,
            token_program: spl_token::ID, system_program: system_program::ID,
        }.to_account_metas(None),
        data: instruction::BuyTestUsdc { lamports }.data(),
    };
    let mut env = setup(false);
    let owner = env.owner.insecure_clone();
    // 2 SOL at $150: 300 mock USDC, no per-trade cap (it is the owner's own SOL).
    env.ok(&[buy(&env, &owner.pubkey(), 2_000_000_000)], &[&owner]);
    assert_eq!(env.balance(&env.vault_usdc), 300_000_000);
    // The agent (or anyone else) cannot.
    let agent = env.agent.insecure_clone();
    env.svm.airdrop(&agent.pubkey(), 3_000_000_000).unwrap();
    assert!(env.send(&[buy(&env, &agent.pubkey(), 1_000_000_000)], &[&agent]).is_err());

    // Live networks refuse it.
    let mut live = setup(true);
    let owner = live.owner.insecure_clone();
    live.fails_with(&[buy(&live, &owner.pubkey(), 1_000_000_000)], &[&owner], VaultError::SwapRouteNotImplemented);
}

// ---------------------------------------------------------------- mainnet (Jupiter)

struct Live {
    env: Env,
    /// A fresh Pyth SOL/USD price of $150.
    price: Pubkey,
    token: Pubkey,
    vault_token: Pubkey,
    pool_usdc: Pubkey,
    pool_token: Pubkey,
    pool: Pubkey,
}

/// A live network: the vault holds 5 USDC and an empty account for TOKEN; the
/// fake Jupiter's pool holds plenty of both.
fn live() -> Live {
    let mut env = setup(true);
    let token = env.new_mint(6);
    let pool = pda(&[b"pool"], &JUPITER_PROGRAM_ID);
    let usdc = env.usdc;
    env.mint_to(&usdc, &env.vault.clone(), 5_000_000);
    let vault_token = env.mint_to(&token, &env.vault.clone(), 0);
    let pool_usdc = env.mint_to(&usdc, &pool, 1_000_000_000);
    let pool_token = env.mint_to(&token, &pool, 1_000_000_000);
    let price = Pubkey::new_unique();
    let now = env.svm.get_sysvar::<Clock>().unix_timestamp;
    set_price(&mut env.svm, price, PYTH_RECEIVER_ID, true, SOL_USD_FEED_ID, 150_00000000, -8, now);
    Live { env, price, token, vault_token, pool_usdc, pool_token, pool }
}

/// The vault's swap_jupiter with a fake route `[mode, route_in, route_out]`.
#[allow(clippy::too_many_arguments)]
fn swap(l: &Live, source: Pubkey, destination: Pubkey, pool_in: Pubkey, pool_out: Pubkey, amount_in: u64, min_out: u64, mode: u8, route_in: u64, route_out: u64) -> Instruction {
    let mut metas = accounts::SwapJupiter {
        agent: l.env.agent.pubkey(), vault: l.env.vault, config: config(), source, destination, jupiter_program: JUPITER_PROGRAM_ID, sol_price: l.price,
    }.to_account_metas(None);
    metas.extend([
        AccountMeta::new_readonly(l.env.vault, false),
        AccountMeta::new(source, false),
        AccountMeta::new(destination, false),
        AccountMeta::new(pool_in, false),
        AccountMeta::new(pool_out, false),
        AccountMeta::new_readonly(l.pool, false),
        AccountMeta::new_readonly(spl_token::ID, false),
    ]);
    let mut data = vec![mode];
    data.extend_from_slice(&route_in.to_le_bytes());
    data.extend_from_slice(&route_out.to_le_bytes());
    Instruction { program_id: agent_vault::ID, accounts: metas, data: instruction::SwapJupiter { amount_in, min_out, data }.data() }
}

fn buy(l: &Live, amount_in: u64, min_out: u64, route_in: u64, route_out: u64) -> Instruction {
    swap(l, l.env.vault_usdc, l.vault_token, l.pool_usdc, l.pool_token, amount_in, min_out, 0, route_in, route_out)
}

#[test]
fn honest_jupiter_buy_and_sell_settle_inside_the_vault() {
    let mut l = live();
    let (admin, agent) = (l.env.admin.insecure_clone(), l.env.agent.insecure_clone());
    l.env.ok(&[buy(&l, CAP, 40_000, CAP, 41_000)], &[&admin, &agent]);
    assert_eq!((l.env.balance(&l.env.vault_usdc), l.env.balance(&l.vault_token)), (4_000_000, 41_000));

    // Selling the position back to USDC is not capped by the per-trade limit or the interval.
    let sell = swap(&l, l.vault_token, l.env.vault_usdc, l.pool_token, l.pool_usdc, 41_000, 1_500_000, 0, 41_000, 1_600_000);
    l.env.ok(&[sell], &[&admin, &agent]);
    assert_eq!((l.env.balance(&l.env.vault_usdc), l.env.balance(&l.vault_token)), (5_600_000, 0));
    let v = l.env.vault_state();
    assert_eq!((v.trades, v.total_usdc_spent, v.total_usdc_bought), (2, CAP, 1_600_000));
}

#[test]
fn hostile_or_out_of_bounds_jupiter_swaps_fail_and_leave_the_vault_unchanged() {
    let mut l = live();
    let (admin, agent) = (l.env.admin.insecure_clone(), l.env.agent.insecure_clone());
    let before = (l.env.balance(&l.env.vault_usdc), l.env.balance(&l.vault_token));

    // Over the per-trade cap.
    l.env.fails_with(&[buy(&l, CAP + 1, 1, CAP + 1, 1)], &[&admin, &agent], VaultError::OverTradeCap);
    // The route takes more than the agent allowed.
    l.env.fails_with(&[buy(&l, 500_000, 1, CAP, 50_000)], &[&admin, &agent], VaultError::SwapOverspent);
    // The route pays less than the minimum.
    l.env.fails_with(&[buy(&l, CAP, 50_000, CAP, 49_999)], &[&admin, &agent], VaultError::SwapUnderdelivered);
    // The route pulls from the account it should pay into.
    let reverse = swap(&l, l.env.vault_usdc, l.vault_token, l.pool_usdc, l.pool_token, CAP, 1, 1, 1, 0);
    assert!(l.env.send(&[reverse], &[&admin, &agent]).is_err());
    // A zero minimum is refused: a route could otherwise pay nothing.
    l.env.fails_with(&[buy(&l, CAP, 0, CAP, 1)], &[&admin, &agent], VaultError::ZeroAmount);

    // Another vault account in the route, writable: refused before Jupiter runs.
    let other = l.env.new_mint(6);
    let vault_other = l.env.mint_to(&other, &l.env.vault.clone(), 7_000_000);
    let mut ix = buy(&l, CAP, 1, CAP, 10);
    ix.accounts.push(AccountMeta::new(vault_other, false));
    l.env.fails_with(&[ix], &[&admin, &agent], VaultError::RouteTouchesVault);
    // Draining that account through the route as the "source" fails: its mint is not USDC and the destination is not USDC.
    let drain = swap(&l, vault_other, l.vault_token, l.pool_token, l.pool_token, 7_000_000, 1, 0, 7_000_000, 1);
    l.env.fails_with(&[drain], &[&admin, &agent], VaultError::NotAgainstUsdc);

    // A different program in Jupiter's place.
    let mut ix = buy(&l, CAP, 1, CAP, 10);
    ix.accounts[5] = AccountMeta::new_readonly(spl_token::ID, false);
    assert!(l.env.send(&[ix], &[&admin, &agent]).is_err());
    // Someone else's key cannot trade the vault.
    let thief = Keypair::new();
    l.env.svm.airdrop(&thief.pubkey(), 1_000_000_000).unwrap();
    let mut ix = buy(&l, CAP, 1, CAP, 10);
    ix.accounts[0] = AccountMeta::new_readonly(thief.pubkey(), true);
    assert!(l.env.send(&[ix], &[&thief]).is_err());
    // A destination the vault does not own.
    let thief_token = l.env.mint_to(&l.token.clone(), &thief.pubkey(), 0);
    let to_thief = swap(&l, l.env.vault_usdc, thief_token, l.pool_usdc, l.pool_token, CAP, 1, 0, CAP, 10);
    assert!(l.env.send(&[to_thief], &[&admin, &agent]).is_err());

    // Paused network; and mock swaps are refused on a live network.
    l.env.set_paused(true);
    l.env.fails_with(&[buy(&l, CAP, 1, CAP, 10)], &[&admin, &agent], VaultError::TradingPaused);
    l.env.set_paused(false);

    assert_eq!((l.env.balance(&l.env.vault_usdc), l.env.balance(&l.vault_token)), before);
    assert_eq!(l.env.balance(&vault_other), 7_000_000);
    assert_eq!(l.env.vault_state().trades, 0);
}

#[test]
fn sol_is_wrapped_inside_the_vault_and_its_conversion_is_capped_at_the_sol_price() {
    let mut l = live();
    let (admin, agent) = (l.env.admin.insecure_clone(), l.env.agent.insecure_clone());
    let vault_wsol = ata(&l.env.vault, &NATIVE_MINT);
    let wrap = |l: &Live, lamports: u64| Instruction {
        program_id: agent_vault::ID,
        accounts: accounts::WrapSol {
            payer: admin.pubkey(), agent: l.env.agent.pubkey(), vault: l.env.vault, config: config(), wsol_mint: NATIVE_MINT, vault_wsol,
            token_program: spl_token::ID, associated_token_program: ATA_PROGRAM, system_program: system_program::ID,
        }.to_account_metas(None),
        data: instruction::WrapSol { lamports }.data(),
    };
    let lamports_before = l.env.svm.get_account(&l.env.vault).unwrap().lamports;
    l.env.ok(&[wrap(&l, 1_000_000_000)], &[&admin, &agent]);
    assert_eq!(l.env.balance(&vault_wsol), 1_000_000_000);
    assert_eq!(l.env.svm.get_account(&l.env.vault).unwrap().lamports, lamports_before - 1_000_000_000);
    // More than the vault holds above its rent reserve.
    l.env.fails_with(&[wrap(&l, 5_000_000_000)], &[&admin, &agent], VaultError::InsufficientFunds);

    // Pyth says $150/SOL, so the 1 USDC cap allows about 0.0066 SOL per conversion.
    // Wrapped SOL cannot be minted; the pool only needs an empty account to receive into.
    let pool_wsol = ata(&l.pool, &NATIVE_MINT);
    l.env.ok(&[create_ata(&admin.pubkey(), &l.pool.clone(), &NATIVE_MINT)], &[&admin]);
    let convert = |l: &Live, lamports: u64, usdc: u64| swap(l, vault_wsol, l.env.vault_usdc, pool_wsol, l.pool_usdc, lamports, 1, 0, lamports, usdc);
    l.env.fails_with(&[convert(&l, 10_000_000, 1_500_000)], &[&admin, &agent], VaultError::OverTradeCap);
    let usdc_before = l.env.balance(&l.env.vault_usdc);
    l.env.ok(&[convert(&l, 6_000_000, 900_000)], &[&admin, &agent]);
    assert_eq!(l.env.balance(&l.env.vault_usdc), usdc_before + 900_000);
    assert_eq!(l.env.balance(&vault_wsol), 1_000_000_000 - 6_000_000);

    // Only a fresh, fully verified Pyth SOL/USD account owned by Pyth's receiver is believed.
    l.env.advance(60);
    let now = l.env.svm.get_sysvar::<Clock>().unix_timestamp;
    let forged = [
        (Pubkey::new_unique(), true, SOL_USD_FEED_ID, now, VaultError::BadPriceAccount), // someone else's account
        (PYTH_RECEIVER_ID, false, SOL_USD_FEED_ID, now, VaultError::BadPriceAccount),     // partially verified
        (PYTH_RECEIVER_ID, true, [9u8; 32], now, VaultError::BadPriceAccount),            // another feed
        (PYTH_RECEIVER_ID, true, SOL_USD_FEED_ID, now - 601, VaultError::StalePrice),     // too old
    ];
    for (owner, full, feed, published, err) in forged {
        // A forger would set a tiny price to make a big conversion look small.
        set_price(&mut l.env.svm, l.price, owner, full, feed, 1_00000000, -8, published);
        l.env.fails_with(&[convert(&l, 100_000_000, 1_000_000)], &[&admin, &agent], err);
    }
}

#[test]
fn the_agent_refills_its_own_gas_from_the_vault_within_limits() {
    let mut env = setup(false);
    let (owner, agent) = (env.owner.insecure_clone(), env.agent.insecure_clone());
    let refill = |env: &Env, who: &Pubkey, lamports: u64| Instruction {
        program_id: agent_vault::ID,
        accounts: accounts::RefillGas { agent: *who, vault: env.vault, config: config() }.to_account_metas(None),
        data: instruction::RefillGas { lamports }.data(),
    };
    let lamports = |env: &Env, k: &Pubkey| env.svm.get_account(k).map_or(0, |a| a.lamports);
    // The owner's setup gives the agent enough for its first transaction fees.
    env.svm.airdrop(&agent.pubkey(), 1_000_000).unwrap();
    let vault_before = lamports(&env, &env.vault);

    env.fails_with(&[refill(&env, &agent.pubkey(), 20_000_001)], &[&agent], VaultError::OverGasCap);
    env.ok(&[refill(&env, &agent.pubkey(), 20_000_000)], &[&agent]); // the agent pays this fee itself
    assert_eq!(lamports(&env, &env.vault), vault_before - 20_000_000);
    assert!(lamports(&env, &agent.pubkey()) > 20_000_000);
    let v = env.vault_state();
    assert_eq!(v.total_gas_lamports, 20_000_000);
    // Not while it still has gas, and not again within the hour even when spent.
    env.fails_with(&[refill(&env, &agent.pubkey(), 1_000_000)], &[&agent], VaultError::GasNotLow);
    let sink = Keypair::new().pubkey();
    let spend = lamports(&env, &agent.pubkey()) - 1_000_000;
    env.ok(&[system_instruction::transfer(&agent.pubkey(), &sink, spend)], &[&agent]);
    env.fails_with(&[refill(&env, &agent.pubkey(), 1_000_000)], &[&agent], VaultError::GasTooSoon);
    env.advance(3_600);
    env.ok(&[refill(&env, &agent.pubkey(), 1_000_000)], &[&agent]);
    // Only the vault's agent, and only while the vault is on.
    let thief = Keypair::new();
    env.svm.airdrop(&thief.pubkey(), 1_000_000).unwrap();
    assert!(env.send(&[refill(&env, &thief.pubkey(), 1_000_000)], &[&thief]).is_err());
    env.configure(false);
    env.advance(3_600);
    env.fails_with(&[refill(&env, &agent.pubkey(), 1_000_000)], &[&agent], VaultError::VaultInactive);
    let _ = owner;
}

#[test]
fn owner_withdraws_any_token_and_only_the_owner_can() {
    let mut l = live();
    let owner = l.env.owner.insecure_clone();
    let withdraw = |l: &Live, who: &Pubkey, amount: u64, close: bool| Instruction {
        program_id: agent_vault::ID,
        accounts: accounts::WithdrawToken {
            owner: *who, vault: l.env.vault, mint: l.env.usdc, vault_token: l.env.vault_usdc, owner_token: ata(who, &l.env.usdc),
            token_program: spl_token::ID, associated_token_program: ATA_PROGRAM, system_program: system_program::ID,
        }.to_account_metas(None),
        data: instruction::WithdrawToken { amount, close }.data(),
    };
    let thief = Keypair::new();
    l.env.svm.airdrop(&thief.pubkey(), 1_000_000_000).unwrap();
    assert!(l.env.send(&[withdraw(&l, &thief.pubkey(), 1, false)], &[&thief]).is_err());

    l.env.ok(&[withdraw(&l, &owner.pubkey(), 2_000_000, false)], &[&owner]);
    assert_eq!(l.env.balance(&ata(&owner.pubkey(), &l.env.usdc)), 2_000_000);
    l.env.fails_with(&[withdraw(&l, &owner.pubkey(), 1, true)], &[&owner], VaultError::AccountNotEmpty);
    l.env.ok(&[withdraw(&l, &owner.pubkey(), 3_000_000, true)], &[&owner]);
    assert!(l.env.svm.get_account(&l.env.vault_usdc).is_none_or(|a| a.lamports == 0));
}
