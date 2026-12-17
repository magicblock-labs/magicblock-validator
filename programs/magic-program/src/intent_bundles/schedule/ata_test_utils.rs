use mbv_core::token_programs::{TOKEN_2022_PROGRAM_ID, TOKEN_PROGRAM_ID};
use solana_account::Account;
use solana_program::{program_option::COption, program_pack::Pack, rent::Rent};
use solana_pubkey::Pubkey;
use spl_token::state::{Account as SplAccount, AccountState};
use spl_token_2022::{
    extension::{
        BaseStateWithExtensionsMut, ExtensionType, StateWithExtensionsMut, set_account_type,
    },
    state::Account as Token2022Account,
};

/// Creates a test ATA (Associated Token Account) with initialized state and zero balance.
///
/// # Arguments
/// * `owner` - The public key of the account owner
/// * `mint` - The public key of the token mint
pub(crate) fn create_ata_account(owner: &Pubkey, mint: &Pubkey) -> Account {
    create_ata_account_with_token_program(owner, mint, TOKEN_PROGRAM_ID, SplAccount::LEN)
}

pub(crate) fn create_token_2022_ata_account(owner: &Pubkey, mint: &Pubkey) -> Account {
    let extension = ExtensionType::ImmutableOwner;
    let data_len = ExtensionType::try_calculate_account_len::<Token2022Account>(&[extension])
        .expect("calculate Token-2022 account length");
    let mut account =
        create_ata_account_with_token_program(owner, mint, TOKEN_2022_PROGRAM_ID, data_len);
    set_account_type::<Token2022Account>(&mut account.data).expect("set Token-2022 account type");
    let mut state = StateWithExtensionsMut::<Token2022Account>::unpack(&mut account.data)
        .expect("unpack Token-2022 account");
    state
        .init_account_extension_from_type(extension)
        .expect("initialize Token-2022 account extension");
    account
}

fn create_ata_account_with_token_program(
    owner: &Pubkey,
    mint: &Pubkey,
    token_program: Pubkey,
    data_len: usize,
) -> Account {
    let token_account = SplAccount {
        mint: *mint,
        owner: *owner,
        amount: 0,
        delegate: COption::None,
        state: AccountState::Initialized,
        is_native: COption::None,
        delegated_amount: 0,
        close_authority: COption::None,
    };

    let mut data = vec![0u8; data_len];
    SplAccount::pack(token_account, &mut data[..SplAccount::LEN]).expect("pack SPL token account");
    let lamports = Rent::default().minimum_balance(data.len());

    Account {
        owner: token_program,
        data,
        lamports,
        executable: false,
        ..Default::default()
    }
}
