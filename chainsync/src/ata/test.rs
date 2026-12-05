use super::*;
use crate::support::{
    Ata, DELEGATED_TOKEN_BALANCE, NATIVE_RESERVE, PROJECTION_SLOT, TOKEN_LAMPORTS,
};

/// Wire offset after the eATA's owner, mint, and amount fields.
const BUMP_OFFSET: usize = 72;

/// Both token programs project canonical identities, preserve extensions, and strip native spending authority.
#[test]
fn canonical_projection_preserves_extensions_and_native_reserve_for_both_token_programs() {
    for program in [spl_token::id(), spl_token_2022::id()] {
        for native in [false, true] {
            let authority = Pubkey::new_unique();
            let Ata {
                ata,
                base,
                eata,
                delegated,
                record,
            } = Ata::new(program, native, authority, PROJECTION_SLOT);
            assert_eq!(companion(ata, &base), Some(eata));
            assert!(
                candidates_from_raw(eata, delegated.read().owner(), delegated.read().data())
                    .unwrap()
                    .contains(&ata)
            );
            let extensions = base.read().data()[TokenAccount::LEN..].to_vec();
            let raw = delegated.read();
            let backing = raw_data(eata, raw.owner(), raw.data()).unwrap();
            let slot = projection_slot(delegation::record(&record).unwrap(), authority).unwrap();
            let result = project(ata, base, &backing, slot).unwrap();
            let image = result.read();
            let token = token_account(ata, image.owner(), image.mode(), image.data()).unwrap();
            assert_eq!(token.amount, DELEGATED_TOKEN_BALANCE);
            assert_eq!(token.close_authority, COption::Some(Pubkey::default()));
            assert_eq!(token.is_native, COption::None);
            assert_eq!(image.owner(), program);
            assert_eq!(image.slot(), PROJECTION_SLOT);
            // Native spending moves to the delegation; only the token's explicit
            // rent reserve remains in the projection, not its original lamports.
            assert_eq!(
                image.lamports(),
                if native { NATIVE_RESERVE } else { TOKEN_LAMPORTS }
            );
            assert_eq!(&image.data()[TokenAccount::LEN..], extensions);
            let projected = result.build();
            assert!(is_projection_of(ata, eata, &projected));
            let transient = AccountBuilder::from(projected)
                .owner(delegation_program_api::id())
                .mode(AccountMode::Undelegating)
                .build();
            assert!(is_projection_of(ata, eata, &transient));
        }
    }
}

/// Noncanonical accounts, wrong authorities, malformed eATA identities, and confinement cannot project.
#[test]
fn projection_rejects_noncanonical_identities_wrong_authority_and_confinement() {
    let authority = Pubkey::new_unique();
    let Ata {
        base, eata, delegated, record, ..
    } = Ata::new(spl_token::id(), false, authority, PROJECTION_SLOT);
    let raw = delegated.read();
    let backing = raw_data(eata, raw.owner(), raw.data()).unwrap();
    let mut metadata = *delegation::record(&record).unwrap();
    let slot = projection_slot(&metadata, authority).unwrap();
    let noncanonical = Pubkey::new_unique();
    assert!(companion(noncanonical, &base).is_none());
    assert!(project(noncanonical, base, &backing, slot).is_none());
    assert!(raw_data(noncanonical, raw.owner(), raw.data()).is_none());
    assert!(projection_slot(&metadata, Pubkey::new_unique()).is_none());

    let mut invalid = raw.data().to_vec();
    invalid[BUMP_OFFSET] = invalid[BUMP_OFFSET].wrapping_add(1);
    assert!(!is_raw_eata(eata, &delegated.data(invalid)));
    metadata.authority = Pubkey::default();
    assert!(projection_slot(&metadata, authority).is_none());
}
