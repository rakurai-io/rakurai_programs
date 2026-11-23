//! Realloc paths in `rakurai_client_config` under the direct-mapping gates.
//!
//! `realloc_account_to_fit` grows via a system-program transfer CPI followed by
//! `AccountInfo::resize`, and shrinks via `resize` followed by direct lamport
//! edits. Each test is run with the gates Off (mainnet today) and On
//! (SIMD-0460 + account_data_direct_mapping).

mod common;

use {
    anchor_lang::{system_program, AccountDeserialize, Discriminator},
    common::*,
    rakurai_client_config::{
        sdk::{instruction::*, *},
        state::{BlockEngineConfig, BlockEngineEntryV4, Config, ConfigLimits, ConfigV4, GlobalConfig, P2cEntryV4, ValidatorConfig, ValidatorProposal},
    },
    solana_signer::Signer,
};

const PROGRAM: &str = "rakurai_client_config";

fn config_with(n: usize) -> Config {
    let mut c = ConfigV4::empty();
    for i in 0..n {
        c.block_engine.sets.push(BlockEngineEntryV4 {
            name: name_from_str(&format!("be{i}")),
            url: BlockEngineConfig {
                url: format!("https://block-engine-{i}.example.com/{}", "x".repeat(150)),
                max_bundles: 0,
                period_ms: 0,
                max_bundle_burst: 0,
            },
            consider_primary: true,
            sch: 0,
            consider: 0,
        });
        c.p2c.sets.push(P2cEntryV4 {
            name: name_from_str(&format!("p2c{i}")),
            url: format!("https://p2c-{i}.example.com/{}", "y".repeat(150)),
            mev: true,
            resell: false,
            enable_tpu_p2c_update: false,
        });
    }
    Config::V4(c)
}

fn expected_len_global(a: &GlobalConfig) -> usize {
    GlobalConfig::serialized_len(a).unwrap()
}

fn assert_rent_exempt(svm: &litesvm::LiteSVM, acc: &solana_account::Account, ctx: &str) {
    assert!(
        acc.lamports >= svm.minimum_balance_for_rent_exemption(acc.data.len()),
        "{ctx}: not rent exempt"
    );
}

#[test]
fn update_global_grow_then_shrink() {
    for gates in ALL_GATES {
        let ctx = format!("[{gates:?}] update_global");
        let id = rakurai_client_config::ID;
        let mut svm = new_svm(gates, &[(PROGRAM, id)]);
        let manager = funded(&mut svm, 10_000_000_000);
        let (global, _) = derive_global_config_address(&id);
        let sys = system_program::ID;

        send(
            &mut svm,
            &[ix(init_global_ix(
                id,
                InitGlobalArgs {
                    config: Config::V4(ConfigV4::empty()),
                    limits: ConfigLimits::default(),
                },
                InitGlobalAccounts { manager: pk(&manager), global, system_program: sys },
            ))],
            &[&manager],
        )
        .unwrap_or_else(|e| panic!("{ctx}: init failed: {e}"));
        let len0 = account(&svm, &global).data.len();

        // Grow: 1 -> 8 sets.
        for n in [1usize, 8] {
            let cfg = config_with(n);
            send(
                &mut svm,
                &[ix(update_global_ix(
                    id,
                    UpdateGlobalArgs { config: cfg.clone() },
                    UpdateGlobalAccounts { manager: pk(&manager), global, system_program: sys },
                ))],
                &[&manager],
            )
            .unwrap_or_else(|e| panic!("{ctx}: grow to {n} failed: {e}"));
            let acc = account(&svm, &global);
            let decoded = GlobalConfig::try_deserialize(&mut &acc.data[..]).expect("decode");
            assert_eq!(decoded.config, cfg, "{ctx}: payload after grow to {n}");
            assert_eq!(acc.data.len(), expected_len_global(&decoded), "{ctx}: len");
            assert!(acc.data.len() > len0, "{ctx}: grew");
            assert_rent_exempt(&svm, &acc, &ctx);
        }
        let grown = account(&svm, &global);

        // Shrink back to empty: excess lamports must go back to the manager.
        let before = svm.get_balance(&manager.pubkey()).unwrap();
        let empty = Config::V4(ConfigV4::empty());
        send(
            &mut svm,
            &[ix(update_global_ix(
                id,
                UpdateGlobalArgs { config: empty.clone() },
                UpdateGlobalAccounts { manager: pk(&manager), global, system_program: sys },
            ))],
            &[&manager],
        )
        .unwrap_or_else(|e| panic!("{ctx}: shrink failed: {e}"));
        let shrunk = account(&svm, &global);
        let decoded = GlobalConfig::try_deserialize(&mut &shrunk.data[..]).expect("decode");
        assert_eq!(decoded.config, empty, "{ctx}: payload after shrink");
        assert_eq!(shrunk.data.len(), len0, "{ctx}: shrunk back to original len");
        assert_eq!(&shrunk.data[..8], GlobalConfig::DISCRIMINATOR, "{ctx}: discriminator");
        assert_rent_exempt(&svm, &shrunk, &ctx);
        assert_eq!(
            shrunk.lamports,
            svm.minimum_balance_for_rent_exemption(len0),
            "{ctx}: excess lamports released"
        );
        let after = svm.get_balance(&manager.pubkey()).unwrap();
        assert!(
            after + 5_000 >= before + (grown.lamports - shrunk.lamports),
            "{ctx}: manager got the refund ({before} -> {after})"
        );
    }
}

#[test]
fn update_proposal_and_approve_realloc() {
    for gates in ALL_GATES {
        let ctx = format!("[{gates:?}] proposal");
        let id = rakurai_client_config::ID;
        let mut svm = new_svm(gates, &[(PROGRAM, id)]);
        let manager = funded(&mut svm, 10_000_000_000);
        let operator = funded(&mut svm, 10_000_000_000);
        let vote = solana_keypair::Keypair::new();
        let vote_pk = pk(&vote);
        let sys = system_program::ID;
        let (global, _) = derive_global_config_address(&id);
        let (validator, _) = derive_validator_config_address(&id, &vote_pk);
        let (proposal, _) = derive_validator_proposal_address(&id, &vote_pk);

        send(
            &mut svm,
            &[
                ix(init_global_ix(
                    id,
                    InitGlobalArgs {
                        config: Config::V4(ConfigV4::empty()),
                        limits: ConfigLimits::default(),
                    },
                    InitGlobalAccounts { manager: pk(&manager), global, system_program: sys },
                )),
                ix(init_validator_ix(
                    id,
                    InitValidatorArgs { operator: pk(&operator) },
                    InitValidatorAccounts {
                        manager: pk(&manager),
                        vote: vote_pk,
                        global,
                        validator,
                        system_program: sys,
                    },
                )),
            ],
            &[&manager],
        )
        .unwrap_or_else(|e| panic!("{ctx}: setup failed: {e}"));

        let prop_accts = || InitProposalAccounts {
            operator: pk(&operator),
            vote: vote_pk,
            validator,
            proposal,
            system_program: sys,
        };
        send(
            &mut svm,
            &[ix(init_proposal_ix(
                id,
                InitProposalArgs { config: config_with(1) },
                prop_accts(),
            ))],
            &[&operator],
        )
        .unwrap_or_else(|e| panic!("{ctx}: init_proposal failed: {e}"));
        let len1 = account(&svm, &proposal).data.len();

        // update_proposal: grow, then shrink.
        for (n, expect_grow) in [(8usize, true), (2, false)] {
            let cfg = config_with(n);
            let prev = account(&svm, &proposal).data.len();
            send(
                &mut svm,
                &[ix(update_proposal_ix(
                    id,
                    UpdateProposalArgs { config: cfg.clone() },
                    UpdateProposalAccounts {
                        operator: pk(&operator),
                        vote: vote_pk,
                        validator,
                        proposal,
                        system_program: sys,
                    },
                ))],
                &[&operator],
            )
            .unwrap_or_else(|e| panic!("{ctx}: update_proposal({n}) failed: {e}"));
            let acc = account(&svm, &proposal);
            let decoded = ValidatorProposal::try_deserialize(&mut &acc.data[..]).expect("decode");
            assert_eq!(decoded.config, cfg, "{ctx}: payload n={n}");
            assert_eq!(acc.data.len() > prev, expect_grow, "{ctx}: direction n={n}");
            assert_eq!(
                acc.data.len(),
                ValidatorProposal::serialized_len(&decoded).unwrap(),
                "{ctx}: len n={n}"
            );
            assert_rent_exempt(&svm, &acc, &ctx);
        }
        assert!(account(&svm, &proposal).data.len() > len1);

        // approve_proposal: grows the live ValidatorConfig from the proposal and closes it.
        let validator_before = account(&svm, &validator).data.len();
        send(
            &mut svm,
            &[ix(approve_proposal_ix(
                id,
                ApproveProposalAccounts {
                    manager: pk(&manager),
                    operator: pk(&operator),
                    vote: vote_pk,
                    global,
                    validator,
                    proposal,
                    system_program: sys,
                },
            ))],
            &[&manager],
        )
        .unwrap_or_else(|e| panic!("{ctx}: approve failed: {e}"));
        let v = account(&svm, &validator);
        assert!(v.data.len() > validator_before, "{ctx}: validator grew");
        let decoded = ValidatorConfig::try_deserialize(&mut &v.data[..]).expect("decode");
        assert_eq!(decoded.config, config_with(2), "{ctx}: approved payload");
        assert_rent_exempt(&svm, &v, &ctx);
        assert!(
            svm.get_account(&addr(&proposal)).map_or(true, |a| a.lamports == 0),
            "{ctx}: proposal closed"
        );
    }
}
