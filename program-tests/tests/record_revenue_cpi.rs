//! `reward_distribution::record_revenue_v1`, called directly and via the
//! `rakurai_tip_manager::change_tip_receiver_v2` CPI (`maybe_record_tip_revenue`),
//! under the direct-mapping gates Off and On.
//!
//! Accounts are written straight into the VM (owner + borsh payload) so the tests
//! don't depend on the full on-chain initialisation chain.

mod common;

use {
    anchor_lang::{AccountDeserialize, AccountSerialize, Discriminator},
    common::*,
    rakurai_activation::state::RakuraiActivationAccount,
    rakurai_tip_manager::{
        sdk::{derive_record_authority_address, instruction::*, *},
        RakuraiTipAccount, RakuraiTipManagerBumps, TipManagerConfigAccount,
    },
    reward_distribution::{
        sdk::instruction::{record_revenue_v1_ix, RecordRevenueArgs, RecordRevenueShareAccounts},
        state::*,
    },
    anchor_lang::prelude::Pubkey,
};

const MAX_EPOCH_ENTRIES: u8 = 4;

fn revenue_vault(
    name: [u8; 32],
    vote: Pubkey,
    record_authority: Pubkey,
    commission_bps: u16,
    bump: u8,
) -> Vec<u8> {
    let acc = RevenueShareAccountV1 {
        share_kind: RevenueKind::Tip,
        name,
        validator_vote: vote,
        initializer: Pubkey::new_unique(),
        manager_authority: Pubkey::new_unique(),
        record_authority,
        max_epoch_entries: MAX_EPOCH_ENTRIES,
        commission_bps,
        commission_account: Pubkey::new_unique(),
        block_reward_conversion_enabled: true,
        ledger: RevenueLedgerV1::default(),
        deficit: 0,
        bump,
    };
    let mut data = Vec::new();
    acc.try_serialize(&mut data).unwrap();
    data.resize(RevenueShareAccountV1::space_for(MAX_EPOCH_ENTRIES as usize), 0);
    data
}

fn decode_vault(data: &[u8]) -> RevenueShareAccountV1 {
    RevenueShareAccountV1::try_deserialize(&mut &data[..]).expect("decode vault")
}

#[test]
fn record_revenue_v1_direct() {
    for gates in ALL_GATES {
        let ctx = format!("[{gates:?}] record_revenue_v1");
        let rd = reward_distribution::ID;
        let mut svm = new_svm(gates, &[("reward_distribution", rd)]);
        let record_auth = funded(&mut svm, 1_000_000_000);
        let vote = Pubkey::new_unique();
        let (vault, bump) =
            reward_distribution::sdk::derive_tip_collection_account_v1_address(&rd, &[7u8; 32], &vote);
        set_account(
            &mut svm,
            &vault,
            &rd,
            revenue_vault([7u8; 32], vote, pk(&record_auth), 0, bump),
            0,
        );

        for amount in [1_000u64, 2_500] {
            send(
                &mut svm,
                &[ix(record_revenue_v1_ix(
                    rd,
                    RecordRevenueArgs { amount },
                    RecordRevenueShareAccounts {
                        revenue_share_account: vault,
                        record_authority: pk(&record_auth),
                    },
                ))],
                &[&record_auth],
            )
            .unwrap_or_else(|e| panic!("{ctx}: {e}"));
        }
        let acc = account(&svm, &vault);
        assert_eq!(acc.data.len(), RevenueShareAccountV1::space_for(MAX_EPOCH_ENTRIES as usize));
        let v = decode_vault(&acc.data);
        assert_eq!(v.ledger.entries.len(), 1, "{ctx}: one epoch row");
        assert_eq!(v.ledger.entries[0].amount, 3_500, "{ctx}: accumulated amount");

        // Wrong signer must be rejected, and must leave the ledger untouched.
        let stranger = funded(&mut svm, 1_000_000_000);
        let err = send(
            &mut svm,
            &[ix(record_revenue_v1_ix(
                rd,
                RecordRevenueArgs { amount: 1 },
                RecordRevenueShareAccounts {
                    revenue_share_account: vault,
                    record_authority: pk(&stranger),
                },
            ))],
            &[&stranger],
        );
        assert!(err.is_err(), "{ctx}: stranger must not record");
        assert_eq!(decode_vault(&account(&svm, &vault).data).ledger.entries[0].amount, 3_500);
    }
}

#[test]
fn change_tip_receiver_v2_records_via_cpi() {
    for gates in ALL_GATES {
        let ctx = format!("[{gates:?}] change_tip_receiver_v2");
        let rd = reward_distribution::ID;
        let tm = rakurai_tip_manager::ID;
        let mut svm = new_svm(
            gates,
            &[("reward_distribution", rd), ("rakurai_tip_manager", tm)],
        );
        let signer = funded(&mut svm, 10_000_000_000);
        let (record_authority, _) = derive_record_authority_address(&tm);

        // Old receiver: a TCAV1 whose record_authority is the tip manager's PDA.
        let old_vote = Pubkey::new_unique();
        let old_name = [9u8; 32];
        let (old_receiver, old_bump) =
            reward_distribution::sdk::derive_tip_collection_account_v1_address(&rd, &old_name, &old_vote);
        set_account(
            &mut svm,
            &old_receiver,
            &rd,
            revenue_vault(old_name, old_vote, record_authority, 0, old_bump),
            0,
        );

        // New receiver: the Rakurai tip TCAV1 for this validator vote (10% commission).
        let new_vote = Pubkey::new_unique();
        let (new_receiver, new_bump) = derive_rakurai_tip_collection_v1_address(&rd, &new_vote);
        set_account(
            &mut svm,
            &new_receiver,
            &rd,
            revenue_vault(RAKURAI_REVENUE_NAME, new_vote, record_authority, 1_000, new_bump),
            0,
        );

        // Tip manager config + 8 tip accounts holding 1_000_000 lamports of tips each.
        let tip_pdas = derive_rakurai_tip_payment_account_pdas(&tm);
        let (config, config_bump) = derive_rakurai_tip_manager_config_account_address(&tm);
        let client_commission_account = Pubkey::new_unique();
        let cfg = TipManagerConfigAccount {
            authority: Pubkey::new_unique(),
            validator_tip_receiver_account: old_receiver,
            client_commission_account,
            client_commission_bps: 1_000,
            bumps: RakuraiTipManagerBumps {
                tip_manager_config: config_bump,
                rakurai_tip_account_0: tip_pdas[0].1,
                rakurai_tip_account_1: tip_pdas[1].1,
                rakurai_tip_account_2: tip_pdas[2].1,
                rakurai_tip_account_3: tip_pdas[3].1,
                rakurai_tip_account_4: tip_pdas[4].1,
                rakurai_tip_account_5: tip_pdas[5].1,
                rakurai_tip_account_6: tip_pdas[6].1,
                rakurai_tip_account_7: tip_pdas[7].1,
            },
        };
        let mut cfg_data = Vec::new();
        cfg.try_serialize(&mut cfg_data).unwrap();
        set_account(&mut svm, &config, &tm, cfg_data, 0);
        let tip_each = 1_000_000u64;
        for (p, _) in &tip_pdas {
            set_account(&mut svm, p, &tm, RakuraiTipAccount::DISCRIMINATOR.to_vec(), tip_each);
        }
        // Client commission account must exist (system-owned, rent-exempt).
        svm.airdrop(&addr(&client_commission_account), 1_000_000_000).unwrap();

        // Enabled activation account for the signer.
        let activation = rakurai_activation::ID;
        let (raa, raa_bump) = Pubkey::find_program_address(
            &[RakuraiActivationAccount::SEED, pk(&signer).as_ref()],
            &activation,
        );
        let mut raa_data = Vec::new();
        RakuraiActivationAccount {
            is_enabled: true,
            proposer: None,
            validator_authority: pk(&signer),
            block_reward_commission_bps: 0,
            client_commission_bps: 0,
            bump: raa_bump,
            hash: None,
        }
        .try_serialize(&mut raa_data)
        .unwrap();
        set_account(&mut svm, &raa, &activation, raa_data, 0);

        let old_before = account(&svm, &old_receiver).lamports;
        let client_before = account(&svm, &client_commission_account).lamports;

        send(
            &mut svm,
            &[ix(change_tip_receiver_v2_ix(
                tm,
                ChangeTipReceiverV2Args,
                ChangeTipReceiverV2Accounts {
                    tip_manager_config: config,
                    old_tip_receiver: old_receiver,
                    new_tip_receiver: new_receiver,
                    client_commission_account,
                    rakurai_tip_account_0: tip_pdas[0].0,
                    rakurai_tip_account_1: tip_pdas[1].0,
                    rakurai_tip_account_2: tip_pdas[2].0,
                    rakurai_tip_account_3: tip_pdas[3].0,
                    rakurai_tip_account_4: tip_pdas[4].0,
                    rakurai_tip_account_5: tip_pdas[5].0,
                    rakurai_tip_account_6: tip_pdas[6].0,
                    rakurai_tip_account_7: tip_pdas[7].0,
                    signer: pk(&signer),
                    record_authority,
                    rakurai_activation_account: raa,
                    reward_distribution_program: rd,
                },
            ))],
            &[&signer],
        )
        .unwrap_or_else(|e| panic!("{ctx}: {e}"));

        let total = tip_each * 8;
        let client_fee = total * 1_000 / 10_000;
        let validator_fee = total - client_fee;

        // The CPI recorded the validator share on the old receiver's ledger...
        let old = account(&svm, &old_receiver);
        let v = decode_vault(&old.data);
        assert_eq!(v.ledger.entries.len(), 1, "{ctx}: ledger row recorded by CPI");
        assert_eq!(v.ledger.entries[0].amount, validator_fee, "{ctx}: recorded amount");
        // ...and the lamports were paid out.
        assert_eq!(old.lamports, old_before + validator_fee, "{ctx}: validator share paid");
        assert_eq!(
            account(&svm, &client_commission_account).lamports,
            client_before + client_fee,
            "{ctx}: client share paid"
        );
        for (p, _) in &tip_pdas {
            assert_eq!(
                account(&svm, p).lamports,
                svm.minimum_balance_for_rent_exemption(8),
                "{ctx}: tip account drained to rent"
            );
        }
        let cfg = TipManagerConfigAccount::try_deserialize(&mut &account(&svm, &config).data[..]).unwrap();
        assert_eq!(cfg.validator_tip_receiver_account, new_receiver, "{ctx}: receiver rotated");
        assert_eq!(cfg.client_commission_bps, 1_000, "{ctx}: commission synced from new receiver");
    }
}
