//! Compatibility for the unsigned payout scheduled by Supersize's Match 3 join.
use hydra_api::instruction::ephemeral;
use magic_program_api::CRANK_PROGRAM_ID;
use solana_instruction::{
    AccountMeta, Instruction, TRANSACTION_LEVEL_STACK_HEIGHT, error::InstructionError,
};
use solana_program_runtime::{declare_process_instruction, invoke_context::InvokeContext};
use solana_pubkey::{Pubkey, pubkey};
use solana_signature::Signature;
use solana_signer::Signer;

const GAME: Pubkey = pubkey!("CyurcRVPuNLbCTBFeqRd3hz2iAA6uqYaBfnDDGeEWCHx");
// Anchor discriminators for join_match3_game_v4 and crank_payout_match3_match.
const JOIN: [u8; 8] = [0x2d, 0xac, 0xf6, 0x99, 0xec, 0x4e, 0xd1, 0xa0];
const PAYOUT: [u8; 8] = [0x1b, 0xb4, 0x2a, 0x77, 0xb1, 0x98, 0xfc, 0x72];

pub(crate) fn wrap_join_payout(
    ctx: &InvokeContext<'_, '_>,
    instructions: &mut [Instruction],
) -> Result<(), InstructionError> {
    // Only the validator constructs wrappers. Reject caller-supplied ones.
    if instructions.iter().any(|ix| ix.program_id == CRANK_PROGRAM_ID) {
        return Err(InstructionError::IncorrectProgramId);
    }
    let [ix] = instructions else { return Ok(()) };
    if ctx.get_stack_height() < 2 {
        return Ok(());
    }
    let parent = ctx
        .transaction_context
        .get_instruction_context_at_nesting_level(ctx.get_stack_height() - 2)?;
    wrap_if_join(ix, parent.get_program_key()?, parent.get_instruction_data());
    Ok(())
}

fn wrap_if_join(ix: &mut Instruction, caller: &Pubkey, data: &[u8]) {
    if caller == &GAME
        && data.starts_with(&JOIN)
        && ix.program_id == GAME
        && ix.data.starts_with(&PAYOUT)
    {
        ix.program_id = CRANK_PROGRAM_ID;
        ix.accounts.insert(0, AccountMeta::new_readonly(GAME, false));
    }
}

// The validator attests to the wrapped call at Create time. This also keeps
// wrappers scheduled before this builtin existed from acquiring authority.
fn approval_message(crank: &Pubkey, ix: &Instruction) -> Result<Vec<u8>, InstructionError> {
    let mut bytes = b"magicblock:supersize:match3:payout:v1".to_vec();
    bytes.extend_from_slice(crank.as_ref());
    bytes.extend_from_slice(
        &wincode::serialize(ix).map_err(|_| InstructionError::InvalidInstructionData)?,
    );
    Ok(bytes)
}

pub fn seal_wrapper(
    ix: &mut Instruction,
    crank: &Pubkey,
    validator: &dyn Signer,
) -> Result<(), InstructionError> {
    let signature = validator
        .try_sign_message(&approval_message(crank, ix)?)
        .map_err(|_| InstructionError::MissingRequiredSignature)?;
    ix.data.extend_from_slice(signature.as_ref());
    Ok(())
}

declare_process_instruction!(
    Entrypoint,
    crate::magicblock_processor::DEFAULT_COMPUTE_UNITS,
    |ctx| {
        let tc = &*ctx.transaction_context;
        let current = tc.get_current_instruction_context()?;
        let previous = current
            .get_index_in_trace()
            .checked_sub(1)
            .ok_or(InstructionError::IncorrectAuthority)?;
        let trigger = tc.get_instruction_context_at_index_in_trace(previous)?;
        if current.get_stack_height() != TRANSACTION_LEVEL_STACK_HEIGHT
            || trigger.get_stack_height() != TRANSACTION_LEVEL_STACK_HEIGHT
            || trigger.get_program_key()? != &ephemeral::PROGRAM_ID
            || trigger.get_instruction_data() != [hydra_api::consts::ix::TRIGGER]
            || current.get_key_of_instruction_account(0)? != &GAME
        {
            return Err(InstructionError::IncorrectAuthority);
        }
        let crank = trigger.get_key_of_instruction_account(0)?;
        let data = current.get_instruction_data();
        let signature_offset =
            data.len().checked_sub(64).ok_or(InstructionError::InvalidInstructionData)?;
        let (payout, sig) = data.split_at(signature_offset);
        if !payout.starts_with(&PAYOUT) {
            return Err(InstructionError::InvalidInstructionData);
        }
        let accounts = (0..current.get_number_of_instruction_accounts())
            .map(|i| {
                if current.is_instruction_account_signer(i)? {
                    return Err(InstructionError::InvalidArgument);
                }
                Ok(AccountMeta {
                    pubkey: *current.get_key_of_instruction_account(i)?,
                    is_writable: current.is_instruction_account_writable(i)?,
                    is_signer: false,
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut ix = Instruction {
            program_id: CRANK_PROGRAM_ID,
            accounts,
            data: payout.to_vec(),
        };
        let signature =
            Signature::try_from(sig).map_err(|_| InstructionError::InvalidInstructionData)?;
        if !signature.verify(
            crate::validator::authority().as_ref(),
            &approval_message(crank, &ix)?,
        ) {
            return Err(InstructionError::IncorrectAuthority);
        }
        let account = trigger.try_borrow_instruction_account(0)?;
        let data = account.get_data();
        use hydra_api::Crank;
        if account.get_owner() != &ephemeral::PROGRAM_ID
            || data.get(..32) != Some(crate::validator::authority().as_ref())
            || data.get(std::mem::offset_of!(Crank, authority_signer)) != Some(&1)
            || data.len() <= hydra_api::CRANK_HEADER_SIZE
        {
            return Err(InstructionError::IncorrectAuthority);
        }
        drop(account);
        ix.program_id = GAME;
        ix.accounts.remove(0);
        ctx.native_invoke_as(CRANK_PROGRAM_ID, ix, &[])
    }
);

#[cfg(test)]
mod tests {
    use engine::testkit::{Pacing, TestEngine};
    use hydra_api::Crank;
    use keeper::testkit::{Dirs, keeper_builder};
    use solana_account::{AccountBuilder, AccountMode, AccountSharedData, ReadableAccount};
    use solana_program_runtime::solana_sbpf::program::BuiltinFunctionDefinition;

    use super::*;

    #[test]
    fn only_the_supersize_join_wraps_its_payout() {
        let payout = Instruction::new_with_bytes(
            GAME,
            &[PAYOUT.as_slice(), &[0xe8, 1, 0, 0]].concat(),
            vec![AccountMeta::new(Pubkey::new_unique(), false)],
        );
        let mut wrapped = payout.clone();
        wrap_if_join(&mut wrapped, &GAME, &JOIN);
        assert_eq!(wrapped.program_id, CRANK_PROGRAM_ID);
        assert_eq!(wrapped.data, payout.data);
        assert_eq!(wrapped.accounts[0], AccountMeta::new_readonly(GAME, false));
        assert_eq!(&wrapped.accounts[1..], payout.accounts);
        for (caller, join, target, payload) in [
            (Pubkey::new_unique(), JOIN, GAME, PAYOUT),
            (GAME, PAYOUT, GAME, PAYOUT),
            (GAME, JOIN, Pubkey::new_unique(), PAYOUT),
            (GAME, JOIN, GAME, JOIN),
        ] {
            let original = Instruction::new_with_bytes(target, &payload, payout.accounts.clone());
            let mut scheduled = original.clone();
            wrap_if_join(&mut scheduled, &caller, &join);
            assert_eq!(scheduled, original);
        }
    }

    declare_process_instruction!(Payout, 1, |ctx| {
        let ix = ctx.transaction_context.get_current_instruction_context()?;
        if ctx.effective_caller()? != Some(CRANK_PROGRAM_ID)
            || ix.is_instruction_account_signer(0)?
            || ix.get_instruction_data() != [PAYOUT.as_slice(), &[0xe8, 1, 0, 0]].concat()
        {
            return Err(InstructionError::IncorrectAuthority);
        }
        ix.try_borrow_instruction_account(0)?.get_data_mut()?[0] += 1;
        Ok(())
    });

    /// Supply the ephemeral ELF built from the Hydra v0.2.2 tag.
    #[tokio::test]
    #[ignore = "requires HYDRA_EPHEMERAL_SO"]
    async fn ordinary_hydra_trigger_executes_one_unsigned_payout() {
        let dirs = Dirs::default();
        let mut builder = keeper_builder(&dirs);
        let hydra = std::fs::read(std::env::var("HYDRA_EPHEMERAL_SO").unwrap()).unwrap();
        builder.programs.insert(ephemeral::PROGRAM_ID, hydra);
        builder.builtins.insert(CRANK_PROGRAM_ID, (Entrypoint::vm, Entrypoint::codegen));
        builder.builtins.insert(GAME, (Payout::vm, Payout::codegen));

        let crank = Pubkey::new_unique();
        let counter = Pubkey::new_unique();
        let authority = builder.authority.pubkey();
        let mut wrapper = Instruction::new_with_bytes(
            CRANK_PROGRAM_ID,
            &[PAYOUT.as_slice(), &[0xe8, 1, 0, 0]].concat(),
            vec![AccountMeta::new_readonly(GAME, false), AccountMeta::new(counter, false)],
        );
        seal_wrapper(&mut wrapper, &crank, builder.authority.local.as_ref()).unwrap();
        // Hydra's on-chain tail uses the sysvar instruction wire format.
        let mut tail = (wrapper.accounts.len() as u16).to_le_bytes().to_vec();
        for meta in &wrapper.accounts {
            tail.push(if meta.is_writable { hydra_api::META_FLAG_WRITABLE } else { 0 });
            tail.extend_from_slice(meta.pubkey.as_ref());
        }
        tail.extend_from_slice(CRANK_PROGRAM_ID.as_ref());
        tail.extend_from_slice(&(wrapper.data.len() as u16).to_le_bytes());
        tail.extend_from_slice(&wrapper.data);
        let mut data = vec![0; Crank::LEN];
        data[..32].copy_from_slice(authority.as_ref());
        data[std::mem::offset_of!(Crank, authority_signer)] = 1;
        data[std::mem::offset_of!(Crank, remaining)] = 1;
        let region = std::mem::offset_of!(Crank, region_len);
        data[region..region + 2].copy_from_slice(&(tail.len() as u16).to_le_bytes());
        data.extend_from_slice(&tail);
        let mut account = AccountSharedData::new(1_000_000, data.len(), &ephemeral::PROGRAM_ID);
        account.set_data_from_slice(&data);
        for (key, value) in
            [(crank, account), (counter, AccountSharedData::new(1_000_000, 1, &GAME))]
        {
            builder.possibly_missing_accounts.insert(
                key,
                AccountBuilder::from(value).mode(AccountMode::Delegated).build(),
            );
        }
        let mut engine = TestEngine::from_builder(dirs, builder, Pacing::External).await;
        assert!(engine.execute(&[wrapper.clone()]).await.is_err());
        let trigger = ephemeral::trigger(crank, authority);
        let mut tampered = wrapper.clone();
        tampered.data[8] ^= 1;
        assert!(engine.execute(&[trigger.clone(), tampered]).await.is_err());
        engine.execute(&[trigger.clone(), wrapper.clone()]).await.unwrap();
        engine.advance(1).await;
        assert_eq!(
            engine.execute(&[trigger, wrapper]).await,
            Err(solana_transaction::TransactionError::InstructionError(
                0,
                InstructionError::Custom(hydra_api::HydraError::Exhausted as u32)
            ))
        );
        assert_eq!(engine.get_account(counter).unwrap().data(), &[1]);
    }
}
