//! Realloc paths in `rakurai_client_config` under the direct-mapping gates.
//!
//! `realloc_account_to_fit` grows via a system-program transfer CPI followed by
//! `AccountInfo::resize`, and shrinks via `resize` followed by direct lamport
//! edits. Each test is run with the gates Off (mainnet today) and On
//! (SIMD-0460 + account_data_direct_mapping).

mod common;

use {
    anchor_lang::{system_program, Discriminator},
    common::{cc::*, *},
    rakurai_client_config::{
        sdk::instruction::*,
        state::{ConfigLimits, GlobalConfig, ValidatorProposal},
    },
};

const SYSTEM_INVOKE: &str = "Program 11111111111111111111111111111111 invoke";

#[test]
fn update_global_grow_then_shrink() {
    for gates in ALL_GATES {
        let mut f = Fixture::new(gates, ConfigLimits::default());
        let ctx = f.ctx("update_global");
        let len0 = account(&f.svm, &f.global).data.len();

        // Grow: 1 -> 8 sets.
        for n in [1usize, 8] {
            let cfg = config_with(n);
            f.send_manager(&[f.update_global(cfg.clone())])
                .unwrap_or_else(|e| panic!("{ctx}: grow to {n} failed: {e}"));
            let acc = account(&f.svm, &f.global);
            let decoded = decode_global(&f.svm, &f.global);
            assert_eq!(decoded.config, cfg, "{ctx}: payload after grow to {n}");
            assert_eq!(acc.data.len(), GlobalConfig::serialized_len(&decoded).unwrap(), "{ctx}: len");
            assert!(acc.data.len() > len0, "{ctx}: grew");
            assert_exact_rent(&f.svm, &f.global, &ctx);
        }
        let grown = account(&f.svm, &f.global);

        // Shrink back to empty: excess lamports must go back to the manager.
        let before = balance(&f.svm, &pk(&f.manager));
        f.send_manager(&[f.update_global(empty_config())])
            .unwrap_or_else(|e| panic!("{ctx}: shrink failed: {e}"));
        let shrunk = account(&f.svm, &f.global);
        assert_eq!(decode_global(&f.svm, &f.global).config, empty_config(), "{ctx}: payload after shrink");
        assert_eq!(shrunk.data.len(), len0, "{ctx}: shrunk back to original len");
        assert_eq!(&shrunk.data[..8], GlobalConfig::DISCRIMINATOR, "{ctx}: discriminator");
        assert_exact_rent(&f.svm, &f.global, &ctx);
        let after = balance(&f.svm, &pk(&f.manager));
        assert_eq!(
            after + 5_000,
            before + (grown.lamports - shrunk.lamports),
            "{ctx}: manager got exactly the refund minus the fee"
        );
    }
}

#[test]
fn update_proposal_and_approve_realloc() {
    for gates in ALL_GATES {
        let mut f = Fixture::new(gates, ConfigLimits::default());
        let ctx = f.ctx("proposal");

        f.send_operator(&[f.init_proposal(config_with(1))])
            .unwrap_or_else(|e| panic!("{ctx}: init_proposal failed: {e}"));
        let len1 = account(&f.svm, &f.proposal).data.len();

        // update_proposal: grow, then shrink.
        for (n, expect_grow) in [(8usize, true), (2, false)] {
            let cfg = config_with(n);
            let prev = account(&f.svm, &f.proposal).data.len();
            f.send_operator(&[f.update_proposal(cfg.clone())])
                .unwrap_or_else(|e| panic!("{ctx}: update_proposal({n}) failed: {e}"));
            let acc = account(&f.svm, &f.proposal);
            let decoded = decode_proposal(&f.svm, &f.proposal);
            assert_eq!(decoded.config, cfg, "{ctx}: payload n={n}");
            assert_eq!(acc.data.len() > prev, expect_grow, "{ctx}: direction n={n}");
            assert_eq!(
                acc.data.len(),
                ValidatorProposal::serialized_len(&decoded).unwrap(),
                "{ctx}: len n={n}"
            );
            assert_exact_rent(&f.svm, &f.proposal, &ctx);
        }
        assert!(account(&f.svm, &f.proposal).data.len() > len1);

        // approve_proposal: grows the live ValidatorConfig from the proposal and closes it.
        let validator_before = account(&f.svm, &f.validator).data.len();
        let proposal_rent = account(&f.svm, &f.proposal).lamports;
        let operator_before = balance(&f.svm, &pk(&f.operator));
        f.send_manager(&[f.approve_proposal()])
            .unwrap_or_else(|e| panic!("{ctx}: approve failed: {e}"));
        assert!(account(&f.svm, &f.validator).data.len() > validator_before, "{ctx}: validator grew");
        assert_eq!(decode_validator(&f.svm, &f.validator).config, config_with(2), "{ctx}: approved payload");
        assert_exact_rent(&f.svm, &f.validator, &ctx);
        assert!(is_closed(&f.svm, &f.proposal), "{ctx}: proposal closed");
        assert_eq!(
            balance(&f.svm, &pk(&f.operator)),
            operator_before + proposal_rent,
            "{ctx}: proposal rent refunded to operator"
        );
    }
}

/// Repeated grow/shrink cycles on the validator PDA must neither leak nor mint lamports.
#[test]
fn update_validator_round_trips_conserve_lamports() {
    for gates in ALL_GATES {
        let mut f = Fixture::new(gates, ConfigLimits::default());
        let ctx = f.ctx("update_validator");
        let manager = pk(&f.manager);
        let sum = |f: &Fixture| balance(&f.svm, &manager) + account(&f.svm, &f.validator).lamports;
        let start = sum(&f);
        let mut fees = 0;
        for n in [3usize, 16, 0, 10, 1, 16, 0] {
            let cfg = config_with(n);
            f.send_manager(&[f.update_validator(cfg.clone())])
                .unwrap_or_else(|e| panic!("{ctx}: n={n}: {e}"));
            fees += 5_000;
            assert_eq!(decode_validator(&f.svm, &f.validator).config, cfg, "{ctx}: n={n}");
            assert_exact_rent(&f.svm, &f.validator, &ctx);
            assert_eq!(sum(&f) + fees, start, "{ctx}: lamports conserved after n={n}");
        }

        // V4 -> V4 migration is a no-op: no realloc, no lamport movement.
        let before = account(&f.svm, &f.validator);
        f.send_manager(&[ix(migrate_validator_to_v4_ix(
            id(),
            UpdateValidatorAccounts {
                manager,
                vote: f.vote,
                global: f.global,
                validator: f.validator,
                system_program: system_program::ID,
            },
        ))])
        .unwrap_or_else(|e| panic!("{ctx}: migrate: {e}"));
        assert_eq!(account(&f.svm, &f.validator), before, "{ctx}: migrate no-op");
    }
}

/// When the PDA already holds enough lamports for the new size, the grow path must skip the
/// transfer CPI and only `resize` (exercises resize without a preceding CPI).
#[test]
fn grow_without_transfer_cpi_when_prefunded() {
    for gates in ALL_GATES {
        let mut f = Fixture::new(gates, ConfigLimits::default());
        let ctx = f.ctx("prefunded grow");
        add_lamports(&mut f.svm, &f.global, 1_000_000_000);
        let before = account(&f.svm, &f.global);
        let cfg = config_with(8);

        let meta = f
            .send_manager(&[f.update_global(cfg.clone())])
            .unwrap_or_else(|e| panic!("{ctx}: {e}"));
        assert!(
            !meta.logs.iter().any(|l| l.starts_with(SYSTEM_INVOKE)),
            "{ctx}: unexpected system transfer CPI:\n{}",
            meta.logs.join("\n")
        );
        let after = account(&f.svm, &f.global);
        assert!(after.data.len() > before.data.len(), "{ctx}: grew");
        assert_eq!(after.lamports, before.lamports, "{ctx}: lamports untouched on grow");
        assert_eq!(decode_global(&f.svm, &f.global).config, cfg, "{ctx}: payload");

        // The matching underfunded grow *does* CPI.
        let meta = f
            .send_manager(&[f.update_validator(config_with(8))])
            .unwrap_or_else(|e| panic!("{ctx}: validator grow: {e}"));
        assert!(
            meta.logs.iter().any(|l| l.starts_with(SYSTEM_INVOKE)),
            "{ctx}: expected system transfer CPI"
        );

        // Shrinking the over-funded account refunds everything above the rent minimum.
        f.send_manager(&[f.update_global(empty_config())])
            .unwrap_or_else(|e| panic!("{ctx}: shrink: {e}"));
        assert_exact_rent(&f.svm, &f.global, &ctx);
    }
}

/// Several realloc instructions on the same accounts inside one transaction: each one sees the
/// previous one's resized buffer.
#[test]
fn multiple_reallocs_in_one_transaction() {
    for gates in ALL_GATES {
        let mut f = Fixture::new(gates, ConfigLimits::default());
        let ctx = f.ctx("multi-realloc tx");
        let sizes = [8usize, 1, 16, 0, 4];
        // Keep the tx under the packet limit: alternate global/validator, small payloads first.
        let mut ixs = vec![cu_limit(1_400_000)];
        for (i, n) in sizes.iter().enumerate() {
            let cfg = config_sized(*n, 40);
            ixs.push(if i % 2 == 0 { f.update_global(cfg) } else { f.update_validator(cfg) });
        }
        ixs.push(f.update_validator(config_sized(3, 40)));
        f.send_manager(&ixs).unwrap_or_else(|e| panic!("{ctx}: {e}"));
        assert_eq!(decode_global(&f.svm, &f.global).config, config_sized(4, 40), "{ctx}: global");
        assert_eq!(decode_validator(&f.svm, &f.validator).config, config_sized(3, 40), "{ctx}: validator");
        assert_exact_rent(&f.svm, &f.global, &ctx);
        assert_exact_rent(&f.svm, &f.validator, &ctx);

        // Grow followed by a failing ix: the whole tx (including the realloc) rolls back.
        let before = account(&f.svm, &f.global);
        let mut bad = config_sized(1, 40);
        if let rakurai_client_config::state::Config::V4(c) = &mut bad {
            c.p2c.sets[0].url.clear(); // UrlEmpty
        }
        let (ixs, m) = ([f.update_global(config_sized(6, 40)), f.update_validator(bad)], f.manager.insecure_clone());
        send_err(
            &mut f.svm,
            &ixs,
            &[&m],
            "UrlEmpty",
            &ctx,
        );
        assert_eq!(account(&f.svm, &f.global), before, "{ctx}: rolled back");
    }
}

/// Grow whose transfer CPI cannot be funded must fail cleanly and leave the PDA intact.
#[test]
fn grow_fails_cleanly_when_payer_underfunded() {
    for gates in ALL_GATES {
        let mut f = Fixture::new(gates, ConfigLimits::default());
        let ctx = f.ctx("underfunded grow");
        let manager = pk(&f.manager);
        // Leave the manager just enough for fees.
        let mut m = account(&f.svm, &manager);
        m.lamports = 1_000_000;
        f.svm.set_account(addr(&manager), m).unwrap();
        let before = account(&f.svm, &f.global);

        let (ixs, m) = ([f.update_global(config_with(16))], f.manager.insecure_clone());
        send_err(
            &mut f.svm,
            &ixs,
            &[&m],
            "insufficient lamports",
            &ctx,
        );
        assert_eq!(account(&f.svm, &f.global), before, "{ctx}: untouched");

        // Shrinking needs no funding and still works.
        f.send_manager(&[f.update_global(empty_config())])
            .unwrap_or_else(|e| panic!("{ctx}: shrink: {e}"));
    }
}

#[test]
fn non_manager_cannot_realloc() {
    for gates in ALL_GATES {
        let mut f = Fixture::new(gates, ConfigLimits::default());
        let ctx = f.ctx("unauthorized");
        let stranger = funded(&mut f.svm, 10_000_000_000);
        let before = account(&f.svm, &f.global);
        let bad = ix(update_global_ix(
            id(),
            UpdateGlobalArgs { config: config_with(4) },
            UpdateGlobalAccounts {
                manager: pk(&stranger),
                global: f.global,
                system_program: system_program::ID,
            },
        ));
        let err = send(&mut f.svm, &[bad], &[&stranger]);
        assert!(err.is_err(), "{ctx}: stranger must be rejected");
        assert_eq!(account(&f.svm, &f.global), before, "{ctx}: untouched");

        // Operator can't touch the proposal of another operator either.
        f.send_operator(&[f.init_proposal(config_with(1))]).unwrap();
        let before = account(&f.svm, &f.proposal);
        let bad = ix(update_proposal_ix(
            id(),
            UpdateProposalArgs { config: config_with(8) },
            UpdateProposalAccounts {
                operator: pk(&stranger),
                vote: f.vote,
                validator: f.validator,
                proposal: f.proposal,
                system_program: system_program::ID,
            },
        ));
        assert!(send(&mut f.svm, &[bad], &[&stranger]).is_err(), "{ctx}: stranger proposal");
        assert_eq!(account(&f.svm, &f.proposal), before, "{ctx}: proposal untouched");
    }
}

/// Close paths (Anchor `close =`): rent goes to the right party, PDAs are gone and can be
/// re-initialised afterwards.
#[test]
fn close_paths_refund_and_allow_reinit() {
    for gates in ALL_GATES {
        let mut f = Fixture::new(gates, ConfigLimits::default());
        let ctx = f.ctx("close");
        let manager = pk(&f.manager);
        let operator = pk(&f.operator);

        // reject_proposal: rent -> operator, live validator config unchanged.
        f.send_operator(&[f.init_proposal(config_with(8))]).unwrap();
        let validator_before = account(&f.svm, &f.validator);
        let rent = account(&f.svm, &f.proposal).lamports;
        let op_before = balance(&f.svm, &operator);
        f.send_manager(&[f.reject_proposal()]).unwrap_or_else(|e| panic!("{ctx}: reject: {e}"));
        assert!(is_closed(&f.svm, &f.proposal), "{ctx}: proposal closed");
        assert_eq!(balance(&f.svm, &operator), op_before + rent, "{ctx}: operator refund");
        assert_eq!(account(&f.svm, &f.validator), validator_before, "{ctx}: validator unchanged");

        // Re-propose after the reject (PDA re-created from a closed state).
        f.send_operator(&[f.init_proposal(config_with(2))])
            .unwrap_or_else(|e| panic!("{ctx}: re-propose: {e}"));
        assert_eq!(decode_proposal(&f.svm, &f.proposal).config, config_with(2));
        f.send_manager(&[f.reject_proposal()]).unwrap();

        // Grow then close validator + global: all rent -> manager.
        f.send_manager(&[f.update_validator(config_with(8)), f.update_global(config_with(8))])
            .unwrap();
        let rent = account(&f.svm, &f.validator).lamports + account(&f.svm, &f.global).lamports;
        let m_before = balance(&f.svm, &manager);
        f.send_manager(&[
            ix(close_validator_ix(
                id(),
                CloseValidatorAccounts { manager, vote: f.vote, global: f.global, validator: f.validator },
            )),
            ix(close_global_ix(id(), CloseGlobalAccounts { manager, global: f.global })),
        ])
        .unwrap_or_else(|e| panic!("{ctx}: close: {e}"));
        assert!(is_closed(&f.svm, &f.validator), "{ctx}: validator closed");
        assert!(is_closed(&f.svm, &f.global), "{ctx}: global closed");
        assert_eq!(balance(&f.svm, &manager) + 5_000, m_before + rent, "{ctx}: manager refund");

        // Global can be initialised again.
        f.send_manager(&[ix(init_global_ix(
            id(),
            InitGlobalArgs { config: config_with(1), limits: ConfigLimits::default() },
            InitGlobalAccounts { manager, global: f.global, system_program: system_program::ID },
        ))])
        .unwrap_or_else(|e| panic!("{ctx}: re-init global: {e}"));
        assert_eq!(decode_global(&f.svm, &f.global).config, config_with(1));
        assert_exact_rent(&f.svm, &f.global, &ctx);
    }
}
