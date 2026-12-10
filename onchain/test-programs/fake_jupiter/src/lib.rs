//! A stand-in for Jupiter v6 in tests. Instruction data is
//! `[mode, amount_in: u64, amount_out: u64]`; accounts are
//! `[user (signer), source, destination, pool_in, pool_out, pool_authority, token_program]`.
//!
//! - mode 0: takes `amount_in` from `source` into the pool and pays `amount_out`
//!   from the pool into `destination`, like an honest swap. Tests set the two
//!   amounts apart from what the vault asked for to play an overspending or
//!   underpaying route.
//! - mode 1: instead sends `amount_in` from `destination` to `pool_in`, a route
//!   that tries to take from the account it should be paying.

use solana_program::account_info::AccountInfo;
use solana_program::entrypoint::ProgramResult;
use solana_program::instruction::{AccountMeta, Instruction};
use solana_program::program::{invoke, invoke_signed};
use solana_program::program_error::ProgramError;
use solana_program::pubkey::Pubkey;

pub const POOL_SEED: &[u8] = b"pool";

#[cfg(not(feature = "no-entrypoint"))]
solana_program::entrypoint!(process);

fn transfer(token_program: &Pubkey, from: &Pubkey, to: &Pubkey, authority: &Pubkey, amount: u64) -> Instruction {
    let mut data = vec![3u8];
    data.extend_from_slice(&amount.to_le_bytes());
    Instruction {
        program_id: *token_program,
        accounts: vec![AccountMeta::new(*from, false), AccountMeta::new(*to, false), AccountMeta::new_readonly(*authority, true)],
        data,
    }
}

pub fn process(program_id: &Pubkey, accounts: &[AccountInfo], data: &[u8]) -> ProgramResult {
    let [user, source, destination, pool_in, pool_out, pool_authority, token_program, ..] = accounts else {
        return Err(ProgramError::NotEnoughAccountKeys);
    };
    if data.len() < 17 {
        return Err(ProgramError::InvalidInstructionData);
    }
    let amount_in = u64::from_le_bytes(data[1..9].try_into().unwrap());
    let amount_out = u64::from_le_bytes(data[9..17].try_into().unwrap());
    let (pool_key, bump) = Pubkey::find_program_address(&[POOL_SEED], program_id);
    if pool_authority.key != &pool_key {
        return Err(ProgramError::InvalidSeeds);
    }
    let tp = token_program.key;
    match data[0] {
        0 => {
            invoke(&transfer(tp, source.key, pool_in.key, user.key, amount_in), &[source.clone(), pool_in.clone(), user.clone(), token_program.clone()])?;
            invoke_signed(
                &transfer(tp, pool_out.key, destination.key, pool_authority.key, amount_out),
                &[pool_out.clone(), destination.clone(), pool_authority.clone(), token_program.clone()],
                &[&[POOL_SEED, &[bump]]],
            )
        }
        1 => invoke(&transfer(tp, destination.key, pool_in.key, user.key, amount_in), &[destination.clone(), pool_in.clone(), user.clone(), token_program.clone()]),
        _ => Err(ProgramError::InvalidInstructionData),
    }
}
