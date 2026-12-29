//! Manager handover for TCAV1 / MCAV1 (`update_manager_authority_v1`) and PSA
//! (`update_p2c_manager_authority`), run natively through the program entrypoint.

use {
    anchor_lang::{
        prelude::*, solana_program::instruction::Instruction, AccountDeserialize, AccountSerialize,
    },
    reward_distribution::{
        sdk::instruction::{
            update_manager_authority_v1_ix, update_p2c_manager_authority_ix,
            UpdateManagerAuthorityV1Accounts, UpdateP2CManagerAuthorityAccounts,
        },
        state::*,
        ErrorCode, ID,
    },
};

const LAMPORTS: u64 = 5_000_000;

fn revenue_vault(share_kind: RevenueKind, manager: Pubkey) -> RevenueShareAccountV1 {
    RevenueShareAccountV1 {
        share_kind,
        name: [7; 32],
        validator_vote: Pubkey::new_unique(),
        initializer: Pubkey::new_unique(),
        manager_authority: manager,
        record_authority: Pubkey::new_unique(),
        max_epoch_entries: 4,
        commission_bps: 500,
        commission_account: Pubkey::new_unique(),
        block_reward_conversion_enabled: false,
        // One claimed and one unclaimed epoch: both must survive the handover.
        ledger: RevenueLedgerV1 {
            entries: vec![
                EpochAmountEntryV1 {
                    epoch: 10,
                    amount: 900,
                    transferred_amount: 900,
                    claimed: true,
                    block_reward_converted: true,
                },
                EpochAmountEntryV1 {
                    epoch: 11,
                    amount: 700,
                    transferred_amount: 300,
                    claimed: false,
                    block_reward_converted: false,
                },
            ],
        },
        deficit: 42,
        bump: 254,
    }
}

fn psa(manager: Pubkey) -> P2CSubscriptionAccount {
    P2CSubscriptionAccount {
        name: [9; 32],
        validator_vote: Pubkey::new_unique(),
        initializer: Pubkey::new_unique(),
        manager_authority: manager,
        record_authority: Pubkey::new_unique(),
        max_epoch_entries: 4,
        commission_bps: 500,
        commission_account: Pubkey::new_unique(),
        grace_epochs: 2,
        block_reward_conversion_enabled: true,
        unpaid_streak: 1,
        status: P2CSubscriptionStatus::InGrace,
        deficit: 42,
        ledger: P2CSubscriptionLedger {
            entries: vec![P2CEpochEntry {
                epoch: 11,
                updates: 3,
                recorded_amount: 700,
                amount_deducted: 0,
                claimed: false,
                block_reward_converted: false,
            }],
        },
        bump: 253,
    }
}

fn bytes<T: AccountSerialize>(account: &T) -> Vec<u8> {
    let mut data = Vec::new();
    account.try_serialize(&mut data).unwrap();
    data.extend_from_slice(&[0; 64]); // unused ledger capacity
    data
}

/// Runs `ix` with `data` in its first account. `signs` overrides which other accounts signed.
fn run(ix: &Instruction, data: &mut [u8], signs: [bool; 2]) -> std::result::Result<(), ProgramError> {
    let (mut vault_lamports, mut current_lamports, mut new_lamports) = (LAMPORTS, 1, 1);
    let (mut current_data, mut new_data) = ([0u8; 0], [0u8; 0]);
    let system = anchor_lang::system_program::ID;
    let m = &ix.accounts;
    assert!(m[0].is_writable && !m[0].is_signer);
    assert!(m[1].is_signer && m[2].is_signer);

    let infos = [
        AccountInfo::new(&m[0].pubkey, false, true, &mut vault_lamports, data, &ID, false),
        AccountInfo::new(&m[1].pubkey, signs[0], false, &mut current_lamports, &mut current_data, &system, false),
        AccountInfo::new(&m[2].pubkey, signs[1], false, &mut new_lamports, &mut new_data, &system, false),
    ];
    let result = reward_distribution::entry(&ID, &infos, &ix.data);
    assert_eq!(infos[0].lamports(), LAMPORTS);
    result
}

fn revenue_ix(manager_authority: Pubkey, new_manager_authority: Pubkey) -> Instruction {
    update_manager_authority_v1_ix(
        ID,
        UpdateManagerAuthorityV1Accounts {
            revenue_share_account: Pubkey::new_unique(),
            manager_authority,
            new_manager_authority,
        },
    )
}

fn psa_ix(manager_authority: Pubkey, new_manager_authority: Pubkey) -> Instruction {
    update_p2c_manager_authority_ix(
        ID,
        UpdateP2CManagerAuthorityAccounts {
            p2c_subscription_account: Pubkey::new_unique(),
            manager_authority,
            new_manager_authority,
        },
    )
}

#[test]
fn tca_and_mca_change_only_the_manager() {
    for kind in [RevenueKind::Tip, RevenueKind::MevShare] {
        let (old, new) = (Pubkey::new_unique(), Pubkey::new_unique());
        let mut expected = revenue_vault(kind, old);
        let mut data = bytes(&expected);

        run(&revenue_ix(old, new), &mut data, [true, true]).unwrap();

        expected.manager_authority = new;
        assert_eq!(data, bytes(&expected));

        // The old manager is out; the new one can hand over again.
        let err = run(&revenue_ix(old, old), &mut data, [true, true]).unwrap_err();
        assert_eq!(err, ErrorCode::Unauthorized.into_program_error());
        run(&revenue_ix(new, old), &mut data, [true, true]).unwrap();
        let account = RevenueShareAccountV1::try_deserialize(&mut &data[..]).unwrap();
        assert_eq!(account.manager_authority, old);
    }
}

#[test]
fn psa_changes_only_the_manager() {
    let (old, new) = (Pubkey::new_unique(), Pubkey::new_unique());
    let mut expected = psa(old);
    let mut data = bytes(&expected);

    run(&psa_ix(old, new), &mut data, [true, true]).unwrap();

    expected.manager_authority = new;
    assert_eq!(data, bytes(&expected));

    let err = run(&psa_ix(old, old), &mut data, [true, true]).unwrap_err();
    assert_eq!(err, ErrorCode::Unauthorized.into_program_error());
}

#[test]
fn rejects_stranger_record_authority_and_missing_signatures() {
    let (manager, new) = (Pubkey::new_unique(), Pubkey::new_unique());
    let vault = revenue_vault(RevenueKind::Tip, manager);
    let escrow = psa(manager);
    let unauthorized = ErrorCode::Unauthorized.into_program_error();
    let not_signer = anchor_lang::error::ErrorCode::AccountNotSigner.into_program_error();

    let cases: [(Vec<u8>, Pubkey, fn(Pubkey, Pubkey) -> Instruction); 2] = [
        (bytes(&vault), vault.record_authority, revenue_ix),
        (bytes(&escrow), escrow.record_authority, psa_ix),
    ];
    for (original, record_authority, build) in cases {
        for (signer, signs, expected) in [
            (Pubkey::new_unique(), [true, true], &unauthorized),
            (record_authority, [true, true], &unauthorized),
            (manager, [false, true], &not_signer),
            (manager, [true, false], &not_signer),
        ] {
            let mut data = original.clone();
            let err = run(&build(signer, new), &mut data, signs).unwrap_err();
            assert_eq!(&err, expected);
            assert_eq!(data, original);
        }
    }
}

#[test]
fn rejects_the_wrong_account_type() {
    let (manager, new) = (Pubkey::new_unique(), Pubkey::new_unique());
    let mismatch = anchor_lang::error::ErrorCode::AccountDiscriminatorMismatch.into_program_error();

    let mut escrow = bytes(&psa(manager));
    assert_eq!(run(&revenue_ix(manager, new), &mut escrow, [true, true]).unwrap_err(), mismatch);

    let mut vault = bytes(&revenue_vault(RevenueKind::Tip, manager));
    assert_eq!(run(&psa_ix(manager, new), &mut vault, [true, true]).unwrap_err(), mismatch);
}

trait IntoProgramError {
    fn into_program_error(self) -> ProgramError;
}

impl<T: Into<Error>> IntoProgramError for T {
    fn into_program_error(self) -> ProgramError {
        self.into().into()
    }
}
