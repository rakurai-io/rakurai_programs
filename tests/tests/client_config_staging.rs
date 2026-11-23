//! Chunked staging uploads in `rakurai_client_config` under the direct-mapping gates.
//!
//! Every `write_*_staging` grows the staging PDA (transfer CPI + resize), and every
//! `commit_*_staging` grows the live PDA in one instruction, then closes staging (Anchor
//! `close =`: lamports moved, data zeroed, owner reassigned).
//!
//! Known limitations pinned here (identical with gates Off and On):
//! - The program uses the default 32 KiB bump allocator, which ignores `RequestHeapFrame`.
//!   Each write deserializes + grows + re-serializes the whole staged `Vec<u8>`, so writes run
//!   out of memory once ~7.7 KB are staged - far below `MAX_STAGING_BYTES` (100 000).
//! - A commit that would grow the live PDA by > `MAX_PERMITTED_DATA_INCREASE` (10 KiB) in one
//!   instruction must fail atomically.

mod common;

use {
    anchor_lang::{
        prelude::{borsh, Pubkey},
        system_program, AccountDeserialize, AccountSerialize,
    },
    common::{cc::*, *},
    rakurai_client_config::{
        sdk::{instruction::*, *},
        state::{Config, ConfigLimits, ConfigStaging, STAGING_KIND_GLOBAL},
    },
};

const CHUNK: usize = 700;

/// Comfortably below the ~7.7 KB the default heap allows a staged buffer to reach.
const STAGEABLE: usize = 6 * 1024;

fn global_staging(f: &Fixture) -> GlobalStagingAccounts {
    GlobalStagingAccounts {
        manager: pk(&f.manager),
        global: f.global,
        staging: derive_global_staging_address(&id()).0,
        system_program: system_program::ID,
    }
}

fn validator_staging(f: &Fixture) -> ValidatorStagingAccounts {
    ValidatorStagingAccounts {
        manager: pk(&f.manager),
        vote: f.vote,
        global: f.global,
        validator: f.validator,
        staging: derive_validator_staging_address(&id(), &f.vote).0,
        system_program: system_program::ID,
    }
}

fn proposal_staging(f: &Fixture) -> ProposalStagingAccounts {
    ProposalStagingAccounts {
        operator: pk(&f.operator),
        vote: f.vote,
        validator: f.validator,
        proposal: f.proposal,
        staging: derive_proposal_staging_address(&id(), &f.vote).0,
        system_program: system_program::ID,
    }
}

fn decode_staging(f: &Fixture, p: &Pubkey) -> ConfigStaging {
    ConfigStaging::try_deserialize(&mut &account(&f.svm, p).data[..]).expect("decode staging")
}

/// Upload `bytes` into an already-initialised staging PDA, one chunk per tx. Checks the
/// staging PDA grows by exactly the chunk each time and stays exactly rent-funded.
fn upload(
    f: &mut Fixture,
    staging: Pubkey,
    bytes: &[u8],
    write: impl Fn(Vec<u8>) -> solana_instruction::Instruction,
    as_operator: bool,
) {
    let ctx = f.ctx("upload");
    for (i, chunk) in bytes.chunks(CHUNK).enumerate() {
        let before = account(&f.svm, &staging).data.len();
        let ixs = [write(chunk.to_vec())];
        let r = if as_operator { f.send_operator(&ixs) } else { f.send_manager(&ixs) };
        r.unwrap_or_else(|e| panic!("{ctx}: chunk {i}: {e}"));
        assert_eq!(account(&f.svm, &staging).data.len(), before + chunk.len(), "{ctx}: chunk {i} len");
        assert_exact_rent(&f.svm, &staging, &ctx);
    }
    assert_eq!(decode_staging(f, &staging).data, bytes, "{ctx}: staged bytes");
}

fn stage_global(f: &mut Fixture, cfg: &Config) -> Pubkey {
    let accts = global_staging(f);
    let bytes = borsh::to_vec(cfg).unwrap();
    let ctx = f.ctx("init_global_staging");
    f.send_manager(&[ix(init_global_staging_ix(
        id(),
        StagingLenArgs { expected_len: bytes.len() as u32 },
        accts,
    ))])
    .unwrap_or_else(|e| panic!("{ctx}: {e}"));
    upload(f, accts.staging, &bytes, |data| ix(write_global_staging_ix(id(), StagingChunkArgs { data }, accts)), false);
    accts.staging
}

/// Write a complete global staging PDA straight into the VM (bypasses the heap-limited writes).
fn inject_global_staging(f: &mut Fixture, cfg: &Config) -> Pubkey {
    let (staging, bump) = derive_global_staging_address(&id());
    let data = borsh::to_vec(cfg).unwrap();
    let acc = ConfigStaging {
        authority: pk(&f.manager),
        bump,
        kind: STAGING_KIND_GLOBAL,
        vote: Pubkey::default(),
        expected_len: data.len() as u32,
        data,
    };
    let mut bytes = Vec::new();
    acc.try_serialize(&mut bytes).unwrap();
    set_account(&mut f.svm, &staging, &id(), bytes, 0);
    staging
}

fn commit_global(f: &Fixture) -> Vec<solana_instruction::Instruction> {
    vec![cu_limit(1_400_000), ix(commit_global_staging_ix(id(), global_staging(f)))]
}

/// Biggest config (sets of 1 KiB URLs) whose borsh payload is <= `max_bytes`.
fn config_up_to(max_bytes: usize) -> Config {
    let mut n = 1;
    while borsh_len(&config_sized(n + 1, 1000)) <= max_bytes {
        n += 1;
    }
    config_sized(n, 1000)
}

#[test]
fn global_staging_upload_and_commit() {
    for gates in ALL_GATES {
        let mut f = Fixture::new(gates, ConfigLimits::default());
        f.raise_limits();
        let ctx = f.ctx("global staging");
        let cfg = config_up_to(STAGEABLE);
        let staging = stage_global(&mut f, &cfg);
        let staging_rent = account(&f.svm, &staging).lamports;
        let global_before = account(&f.svm, &f.global);
        let manager_before = balance(&f.svm, &pk(&f.manager));

        let ixs = commit_global(&f);
        f.send_manager(&ixs).unwrap_or_else(|e| panic!("{ctx}: commit: {e}"));

        let global = account(&f.svm, &f.global);
        assert_eq!(decode_global(&f.svm, &f.global).config, cfg, "{ctx}: committed payload");
        assert_exact_rent(&f.svm, &f.global, &ctx);
        assert!(is_closed(&f.svm, &staging), "{ctx}: staging closed");
        let grow_cost = global.lamports - global_before.lamports;
        assert_eq!(
            balance(&f.svm, &pk(&f.manager)) + grow_cost + 5_000,
            manager_before + staging_rent,
            "{ctx}: manager paid the grow and got staging rent back"
        );

        // Staging PDA can be re-created after the close and a shrinking commit works too.
        let staging = stage_global(&mut f, &config_with(1));
        let ixs = commit_global(&f);
        f.send_manager(&ixs).unwrap_or_else(|e| panic!("{ctx}: shrinking commit: {e}"));
        assert_eq!(decode_global(&f.svm, &f.global).config, config_with(1), "{ctx}: shrunk payload");
        assert_exact_rent(&f.svm, &f.global, &ctx);
        assert!(is_closed(&f.svm, &staging), "{ctx}: staging closed again");
    }
}

/// Commits around / past the 10 KiB per-ix growth cap (staging PDA injected directly, since
/// writes can't get there): must succeed or fail atomically - live PDA untouched, staging still
/// present to abort. Today the 32 KiB heap binds first (OOM) in both modes, so the
/// `InvalidRealloc` path is unreachable; the assertion accepts either.
#[test]
fn global_staging_commit_realloc_cap() {
    for gates in ALL_GATES {
        let mut f = Fixture::new(gates, ConfigLimits::default());
        f.raise_limits();
        let ctx = f.ctx("commit cap");
        let base = account(&f.svm, &f.global).data.len();

        // Largest config whose commit grows the PDA by < 10 KiB.
        let fits = config_up_to(MAX_PERMITTED_DATA_INCREASE - 512);
        let staging = inject_global_staging(&mut f, &fits);
        let ixs = commit_global(&f);
        match f.send_manager(&ixs) {
            Ok(_) => {
                let grown = account(&f.svm, &f.global).data.len() - base;
                assert!(grown < MAX_PERMITTED_DATA_INCREASE, "{ctx}: grew {grown}");
                assert_eq!(decode_global(&f.svm, &f.global).config, fits, "{ctx}: payload");
                assert_exact_rent(&f.svm, &f.global, &ctx);
                assert!(is_closed(&f.svm, &staging), "{ctx}: staging closed");
            }
            // ~10 KB staged + parsed + re-serialized may not fit the 32 KiB heap either; that
            // must still be an atomic failure, never a partial write.
            Err(e) => {
                assert!(e.contains("out of memory"), "{ctx}: unexpected failure:\n{e}");
                println!("{ctx}: ~10 KiB commit OOMs on the default heap");
            }
        }

        // Past the cap.
        let mut f = Fixture::new(gates, ConfigLimits::default());
        f.raise_limits();
        let too_big = config_up_to(MAX_PERMITTED_DATA_INCREASE + 2048);
        assert!(borsh_len(&too_big) > MAX_PERMITTED_DATA_INCREASE);
        let staging = inject_global_staging(&mut f, &too_big);
        let global_before = account(&f.svm, &f.global);
        let staging_before = account(&f.svm, &staging);
        let ixs = commit_global(&f);
        let err = f.send_manager(&ixs).expect_err(&format!("{ctx}: > 10 KiB commit must fail"));
        assert!(
            err.contains("InvalidRealloc") || err.contains("out of memory"),
            "{ctx}: unexpected failure:\n{err}"
        );
        println!("{ctx}: > 10 KiB commit failed with {}", err.lines().next().unwrap_or_default());
        assert_eq!(account(&f.svm, &f.global), global_before, "{ctx}: global untouched");
        assert_eq!(account(&f.svm, &staging), staging_before, "{ctx}: staging untouched");
        abort_global(&mut f);
    }
}

fn abort_global(f: &mut Fixture) {
    let a = global_staging(f);
    let ctx = f.ctx("abort");
    f.send_manager(&[ix(abort_global_staging_ix(
        id(),
        AbortGlobalStagingAccounts { manager: a.manager, staging: a.staging },
    ))])
    .unwrap_or_else(|e| panic!("{ctx}: {e}"));
    assert!(is_closed(&f.svm, &a.staging), "{ctx}: staging closed");
}

#[test]
fn global_staging_abort_and_guards() {
    for gates in ALL_GATES {
        let mut f = Fixture::new(gates, ConfigLimits::default());
        let ctx = f.ctx("staging guards");
        let accts = global_staging(&f);
        let cfg = config_with(4);
        let bytes = borsh::to_vec(&cfg).unwrap();
        let m = f.manager.insecure_clone();

        // expected_len bounds.
        for bad in [0u32, rakurai_client_config::state::MAX_STAGING_BYTES + 1] {
            send_err(
                &mut f.svm,
                &[ix(init_global_staging_ix(id(), StagingLenArgs { expected_len: bad }, accts))],
                &[&m],
                "StagingTooLarge",
                &ctx,
            );
        }

        f.send_manager(&[ix(init_global_staging_ix(
            id(),
            StagingLenArgs { expected_len: bytes.len() as u32 },
            accts,
        ))])
        .unwrap();
        let half = &bytes[..bytes.len() / 2];
        upload(&mut f, accts.staging, half, |data| ix(write_global_staging_ix(id(), StagingChunkArgs { data }, accts)), false);

        // Commit before the upload is complete.
        let before = account(&f.svm, &f.global);
        send_err(&mut f.svm, &[ix(commit_global_staging_ix(id(), accts))], &[&m], "StagingIncomplete", &ctx);
        assert_eq!(account(&f.svm, &f.global), before);

        // Overflowing expected_len is rejected and leaves the staged bytes alone.
        let staged = account(&f.svm, &accts.staging);
        send_err(
            &mut f.svm,
            &[ix(write_global_staging_ix(id(), StagingChunkArgs { data: vec![0u8; bytes.len()] }, accts))],
            &[&m],
            "StagingLengthMismatch",
            &ctx,
        );
        assert_eq!(account(&f.svm, &accts.staging), staged, "{ctx}: staging untouched");

        // Abort: rent back to manager, live config untouched.
        let rent = staged.lamports;
        let m_before = balance(&f.svm, &pk(&f.manager));
        abort_global(&mut f);
        assert_eq!(balance(&f.svm, &pk(&f.manager)) + 5_000, m_before + rent, "{ctx}: abort refund");
        assert_eq!(account(&f.svm, &f.global), before);

        // Garbage payload of the right length: deserialize failure, atomically.
        f.send_manager(&[ix(init_global_staging_ix(id(), StagingLenArgs { expected_len: 64 }, accts))])
            .unwrap();
        f.send_manager(&[ix(write_global_staging_ix(id(), StagingChunkArgs { data: vec![0xff; 64] }, accts))])
            .unwrap();
        send_err(&mut f.svm, &[ix(commit_global_staging_ix(id(), accts))], &[&m], "StagingDeserializeFailed", &ctx);
        assert_eq!(account(&f.svm, &f.global), before);
        abort_global(&mut f);

        // Non-manager can't write into the staging PDA.
        f.send_manager(&[ix(init_global_staging_ix(
            id(),
            StagingLenArgs { expected_len: bytes.len() as u32 },
            accts,
        ))])
        .unwrap();
        let stranger = funded(&mut f.svm, 10_000_000_000);
        let mut bad = accts;
        bad.manager = pk(&stranger);
        let staged = account(&f.svm, &accts.staging);
        assert!(
            send(&mut f.svm, &[ix(write_global_staging_ix(id(), StagingChunkArgs { data: vec![1; 8] }, bad))], &[&stranger]).is_err(),
            "{ctx}: stranger write"
        );
        assert_eq!(account(&f.svm, &accts.staging), staged);
    }
}

#[test]
fn validator_staging_commit() {
    for gates in ALL_GATES {
        let mut f = Fixture::new(gates, ConfigLimits::default());
        f.raise_limits();
        let ctx = f.ctx("validator staging");
        let accts = validator_staging(&f);
        let cfg = config_up_to(STAGEABLE);
        let bytes = borsh::to_vec(&cfg).unwrap();
        f.send_manager(&[ix(init_validator_staging_ix(
            id(),
            StagingLenArgs { expected_len: bytes.len() as u32 },
            accts,
        ))])
        .unwrap_or_else(|e| panic!("{ctx}: init: {e}"));
        upload(&mut f, accts.staging, &bytes, |data| ix(write_validator_staging_ix(id(), StagingChunkArgs { data }, accts)), false);

        f.send_manager(&[cu_limit(1_400_000), ix(commit_validator_staging_ix(id(), accts))])
            .unwrap_or_else(|e| panic!("{ctx}: commit: {e}"));
        assert_eq!(decode_validator(&f.svm, &f.validator).config, cfg, "{ctx}: payload");
        assert_exact_rent(&f.svm, &f.validator, &ctx);
        assert!(is_closed(&f.svm, &accts.staging), "{ctx}: staging closed");

        // Abort path.
        f.send_manager(&[ix(init_validator_staging_ix(id(), StagingLenArgs { expected_len: 10 }, accts))])
            .unwrap();
        f.send_manager(&[ix(abort_validator_staging_ix(
            id(),
            AbortValidatorStagingAccounts { manager: accts.manager, vote: f.vote, staging: accts.staging },
        ))])
        .unwrap_or_else(|e| panic!("{ctx}: abort: {e}"));
        assert!(is_closed(&f.svm, &accts.staging), "{ctx}: aborted");
    }
}

/// Operator stages a large proposal, manager approves it: approve grows the live validator PDA
/// by the proposal size in one ix, then closes the proposal.
#[test]
fn proposal_staging_commit_then_approve() {
    for gates in ALL_GATES {
        let mut f = Fixture::new(gates, ConfigLimits::default());
        f.raise_limits();
        let ctx = f.ctx("proposal staging");
        f.send_operator(&[f.init_proposal(empty_config())])
            .unwrap_or_else(|e| panic!("{ctx}: init_proposal: {e}"));
        let accts = proposal_staging(&f);
        let cfg = config_up_to(STAGEABLE);
        let bytes = borsh::to_vec(&cfg).unwrap();
        f.send_operator(&[ix(init_proposal_staging_ix(
            id(),
            StagingLenArgs { expected_len: bytes.len() as u32 },
            accts,
        ))])
        .unwrap_or_else(|e| panic!("{ctx}: init staging: {e}"));
        upload(&mut f, accts.staging, &bytes, |data| ix(write_proposal_staging_ix(id(), StagingChunkArgs { data }, accts)), true);

        f.send_operator(&[cu_limit(1_400_000), ix(commit_proposal_staging_ix(id(), accts))])
            .unwrap_or_else(|e| panic!("{ctx}: commit: {e}"));
        assert_eq!(decode_proposal(&f.svm, &f.proposal).config, cfg, "{ctx}: proposal payload");
        assert_exact_rent(&f.svm, &f.proposal, &ctx);
        assert!(is_closed(&f.svm, &accts.staging), "{ctx}: staging closed");

        f.send_manager(&[cu_limit(1_400_000), f.approve_proposal()])
            .unwrap_or_else(|e| panic!("{ctx}: approve: {e}"));
        assert_eq!(decode_validator(&f.svm, &f.validator).config, cfg, "{ctx}: approved");
        assert_exact_rent(&f.svm, &f.validator, &ctx);
        assert!(is_closed(&f.svm, &f.proposal), "{ctx}: proposal closed");

        // Abort path.
        f.send_operator(&[f.init_proposal(empty_config())]).unwrap();
        f.send_operator(&[ix(init_proposal_staging_ix(id(), StagingLenArgs { expected_len: 10 }, accts))])
            .unwrap();
        f.send_operator(&[ix(abort_proposal_staging_ix(
            id(),
            AbortProposalStagingAccounts { operator: accts.operator, vote: f.vote, staging: accts.staging },
        ))])
        .unwrap_or_else(|e| panic!("{ctx}: abort: {e}"));
        assert!(is_closed(&f.svm, &accts.staging), "{ctx}: aborted");
    }
}

/// KNOWN LIMITATION (both gate modes): staging writes OOM on the fixed 32 KiB heap once
/// ~7.7 KB are staged, and `RequestHeapFrame` does not help because the program uses the
/// default allocator (fixed `HEAP_LENGTH`). Pins the current behaviour - if this test starts
/// failing because writes get further, the program was fixed: update the test + `STAGEABLE`.
#[test]
fn staging_write_default_heap_limit() {
    for gates in ALL_GATES {
        let mut f = Fixture::new(gates, ConfigLimits::default());
        let ctx = f.ctx("default heap");
        let accts = global_staging(&f);
        let total = 16 * 1024u32;
        f.send_manager(&[ix(init_global_staging_ix(id(), StagingLenArgs { expected_len: total }, accts))])
            .unwrap();
        let write = || ix(write_global_staging_ix(id(), StagingChunkArgs { data: vec![7u8; CHUNK] }, accts));
        let mut staged = 0usize;
        let oom = loop {
            match f.send_manager(&[write()]) {
                Ok(_) => staged += CHUNK,
                Err(e) => break e,
            }
            assert!(staged < total as usize, "{ctx}: no OOM up to {staged} bytes - limitation fixed? update this test");
        };
        assert!(oom.contains("out of memory"), "{ctx}: expected OOM, got:\n{oom}");
        assert!(staged > STAGEABLE, "{ctx}: OOM'd at {staged} < STAGEABLE ({STAGEABLE})");
        println!("{ctx}: staging writes OOM after {staged} staged bytes");

        // A max heap frame changes nothing, and the failed writes left staging intact.
        let m = f.manager.insecure_clone();
        send_err(&mut f.svm, &[heap_frame(256 * 1024), write()], &[&m], "out of memory", &ctx);
        assert_eq!(decode_staging(&f, &accts.staging).data.len(), staged, "{ctx}: staging intact");
    }
}
