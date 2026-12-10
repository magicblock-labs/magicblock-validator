//! Legacy top-level instruction context for allowlisted scheduled targets.
use hydra_api::instruction::ephemeral;
use magic_program_api::CRANK_PROGRAM_ID;
use solana_instruction::{AccountMeta, Instruction, TRANSACTION_LEVEL_STACK_HEIGHT};
use solana_instruction_error::InstructionError;
use solana_program_runtime::declare_process_instruction;
use solana_pubkey::Pubkey;
use solana_signature::Signature;
use solana_signer::Signer;

use crate::metrics;

// The validator attests to the wrapped call at Create time. This also keeps
// wrappers scheduled before this builtin existed from acquiring authority.
fn approval_message(crank: &Pubkey, ix: &Instruction) -> Result<Vec<u8>, InstructionError> {
    let mut bytes = b"magicblock:legacy-crank:v1".to_vec();
    bytes.extend_from_slice(crank.as_ref());
    bytes.extend_from_slice(
        &wincode::serialize(ix).map_err(|_| InstructionError::InvalidInstructionData)?,
    );
    Ok(bytes)
}

pub fn wrap_instruction(
    ix: &mut Instruction,
    crank: &Pubkey,
    validator: &dyn Signer,
) -> Result<(), InstructionError> {
    ix.accounts.insert(0, AccountMeta::new_readonly(ix.program_id, false));
    ix.program_id = CRANK_PROGRAM_ID;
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
        if current.get_stack_height() != TRANSACTION_LEVEL_STACK_HEIGHT {
            return Err(InstructionError::IncorrectAuthority);
        }
        // Trigger verifies a contiguous list. Count only top-level siblings and
        // reject trailing instructions beyond the verified list.
        let mut position = 0;
        let mut index = current.get_index_in_trace();
        let trigger = loop {
            index = index.checked_sub(1).ok_or(InstructionError::IncorrectAuthority)?;
            let previous = tc.get_instruction_context_at_index_in_trace(index)?;
            if previous.get_stack_height() != TRANSACTION_LEVEL_STACK_HEIGHT {
                continue;
            }
            if previous.get_program_key()? == &ephemeral::PROGRAM_ID
                && previous.get_instruction_data() == [hydra_api::consts::ix::TRIGGER]
            {
                break previous;
            }
            position += 1;
            if position >= hydra_api::MAX_INSTRUCTIONS {
                return Err(InstructionError::IncorrectAuthority);
            }
        };
        let crank = trigger.get_key_of_instruction_account(0)?;
        let target = *current.get_key_of_instruction_account(0)?;
        let wrapper_data = current.get_instruction_data();
        let signature_offset = wrapper_data
            .len()
            .checked_sub(64)
            .ok_or(InstructionError::InvalidInstructionData)?;
        let (payload, sig) = wrapper_data.split_at(signature_offset);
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
            data: payload.to_vec(),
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
        {
            return Err(InstructionError::IncorrectAuthority);
        }
        let stored = hydra_api::instruction::scheduled_ixs_from_crank(data)
            .ok_or(InstructionError::InvalidAccountData)?;
        let expected = stored.get(position).ok_or(InstructionError::IncorrectAuthority)?;
        if expected.program_id != CRANK_PROGRAM_ID
            || expected.accounts != ix.accounts
            || expected.data != wrapper_data
        {
            return Err(InstructionError::IncorrectAuthority);
        }
        drop(account);
        ix.program_id = target;
        ix.accounts.remove(0);
        metrics::invoke_wrapper();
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

    const TARGET: Pubkey = Pubkey::new_from_array([73; 32]);
    declare_process_instruction!(Counter, 1, |ctx| {
        let ix = ctx.transaction_context.get_current_instruction_context()?;
        let sysvar = ix.try_borrow_instruction_account(1)?;
        let mut bytes = sysvar.get_data().to_vec();
        let mut lamports = 0;
        let info = solana_account_info::AccountInfo::new(
            ix.get_key_of_instruction_account(1)?,
            false,
            false,
            &mut lamports,
            &mut bytes,
            sysvar.get_owner(),
            false,
        );
        let top = solana_instructions_sysvar::get_instruction_relative(0, &info)
            .map_err(|_| InstructionError::UnsupportedSysvar)?;
        if top.program_id != CRANK_PROGRAM_ID
            || ix.is_instruction_account_signer(0)?
            || ix.get_instruction_data() != [42]
        {
            return Err(InstructionError::IncorrectAuthority);
        }
        let mut counter = ix.try_borrow_instruction_account(0)?;
        let value = counter.get_data()[0];
        let expected = u8::from(ix.get_program_key()? != &TARGET);
        if value != expected {
            return Err(InstructionError::InvalidAccountData);
        }
        if expected == 0 {
            counter.get_data_mut()?[0] = 1;
        }
        Ok(())
    });

    /// Supply the ephemeral ELF built from the Hydra v0.2.2 tag.
    #[tokio::test]
    #[ignore = "requires HYDRA_EPHEMERAL_SO"]
    async fn scheduled_program_reads_legacy_top_level_id() {
        let dirs = Dirs::default();
        let mut builder = keeper_builder(&dirs);
        let hydra = std::fs::read(std::env::var("HYDRA_EPHEMERAL_SO").unwrap()).unwrap();
        builder.programs.insert(ephemeral::PROGRAM_ID, hydra);
        builder.builtins.insert(CRANK_PROGRAM_ID, (Entrypoint::vm, Entrypoint::codegen));
        builder.builtins.insert(TARGET, (Counter::vm, Counter::codegen));

        let crank = Pubkey::new_unique();
        let counter = Pubkey::new_unique();
        let authority = builder.authority.pubkey();
        let mut wrapper = Instruction::new_with_bytes(
            TARGET,
            &[42],
            vec![
                AccountMeta::new(counter, false),
                AccountMeta::new_readonly(solana_instructions_sysvar::ID, false),
            ],
        );
        let second_target = Pubkey::new_unique();
        builder.builtins.insert(second_target, (Counter::vm, Counter::codegen));
        let mut second = wrapper.clone();
        second.program_id = second_target;
        wrap_instruction(&mut second, &crank, builder.authority.local.as_ref()).unwrap();
        wrap_instruction(&mut wrapper, &crank, builder.authority.local.as_ref()).unwrap();
        // Hydra's on-chain tail uses the sysvar instruction wire format.
        let encode = |wrapper: &Instruction| {
            let mut tail = (wrapper.accounts.len() as u16).to_le_bytes().to_vec();
            for meta in &wrapper.accounts {
                tail.push(if meta.is_writable { hydra_api::META_FLAG_WRITABLE } else { 0 });
                tail.extend_from_slice(meta.pubkey.as_ref());
            }
            tail.extend_from_slice(CRANK_PROGRAM_ID.as_ref());
            tail.extend_from_slice(&(wrapper.data.len() as u16).to_le_bytes());
            tail.extend_from_slice(&wrapper.data);
            tail
        };
        let mut tail = encode(&wrapper);
        tail.extend(encode(&second));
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
            [(crank, account), (counter, AccountSharedData::new(1_000_000, 1, &TARGET))]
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
        tampered.data[0] ^= 1;
        assert!(engine.execute(&[trigger.clone(), tampered]).await.is_err());
        let replay = [trigger.clone(), wrapper.clone(), second.clone()];
        let extra = [trigger.clone(), wrapper.clone(), second, wrapper.clone()];
        assert!(engine.execute(&extra).await.is_err());
        assert_eq!(engine.get_account(counter).unwrap().data(), &[0]);
        engine.execute(&replay).await.unwrap();
        engine.advance(1).await;
        assert_eq!(
            engine.execute(&replay).await,
            Err(solana_transaction::TransactionError::InstructionError(
                0,
                InstructionError::Custom(hydra_api::HydraError::Exhausted as u32)
            ))
        );
        assert_eq!(engine.get_account(counter).unwrap().data(), &[1]);
    }
}
