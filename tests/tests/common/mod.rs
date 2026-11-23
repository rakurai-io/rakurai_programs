//! Shared LiteSVM helpers: feature-gate modes, program loading, tx plumbing.
#![allow(dead_code)]

pub mod cc;

use {
    agave_feature_set::{
        account_data_direct_mapping, enable_sbpf_v3_deployment_and_execution,
        virtual_address_space_adjustments,
    },
    anchor_lang::prelude::Pubkey,
    litesvm::{types::TransactionMetadata, LiteSVM},
    solana_account::Account,
    solana_instruction::{AccountMeta, Instruction},
    solana_keypair::Keypair,
    solana_message::{Message, VersionedMessage},
    solana_signer::Signer,
    solana_transaction::versioned::VersionedTransaction,
    std::{
        path::{Path, PathBuf},
        time::SystemTime,
    },
};

/// Which direct-mapping gates are active in the simulated cluster.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gates {
    /// Mainnet today: neither `virtual_address_space_adjustments` (SIMD-0460)
    /// nor `account_data_direct_mapping` is active.
    Off,
    /// Both gates active (devnet / testnet today, mainnet after activation).
    On,
}

pub const ALL_GATES: [Gates; 2] = [Gates::Off, Gates::On];

/// `MAX_PERMITTED_DATA_INCREASE`: max growth of one account within one instruction.
pub const MAX_PERMITTED_DATA_INCREASE: usize = 10 * 1024;

pub fn feature_set(gates: Gates) -> agave_feature_set::FeatureSet {
    let mut fs = LiteSVM::mainnet_feature_set();
    // Keep the executable format constant across both modes so only the
    // direct-mapping gates differ between runs.
    fs.activate(&enable_sbpf_v3_deployment_and_execution::id(), 0);
    match gates {
        Gates::Off => {
            fs.deactivate(&virtual_address_space_adjustments::id());
            fs.deactivate(&account_data_direct_mapping::id());
        }
        Gates::On => {
            fs.activate(&virtual_address_space_adjustments::id(), 0);
            fs.activate(&account_data_direct_mapping::id(), 0);
        }
    }
    fs
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn deploy_dir() -> PathBuf {
    std::env::var_os("SBF_OUT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| repo_root().join("target/deploy"))
}

fn newest_mtime(dir: &Path) -> Option<SystemTime> {
    let mut newest = None;
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        let t = if path.is_dir() {
            newest_mtime(&path)
        } else {
            entry.metadata().and_then(|m| m.modified()).ok()
        };
        newest = newest.max(t);
    }
    newest
}

/// Refuse to run against a `.so` older than the program's sources: a stale build silently
/// tests old code (or fails every ix with `DeclaredProgramIdMismatch` after an id change).
/// `ALLOW_STALE_SBF=1` skips this, e.g. when pointing `SBF_OUT_DIR` at a downloaded release build.
fn check_binary(name: &str, path: &Path) {
    if std::env::var_os("ALLOW_STALE_SBF").is_some() {
        return;
    }
    let so_time = std::fs::metadata(path).and_then(|m| m.modified()).ok();
    let src_dir = repo_root().join("programs").join(name);
    if let (Some(so), Some(src)) = (so_time, newest_mtime(&src_dir.join("src"))) {
        assert!(
            so >= src,
            "{} is older than {}/src - rebuild with `cargo build-sbf` (or set ALLOW_STALE_SBF=1)",
            path.display(),
            src_dir.display()
        );
    }
}

/// Fresh VM with the requested gate state and the named programs loaded
/// from `target/deploy/<name>.so` (run `cargo build-sbf` first).
pub fn new_svm(gates: Gates, programs: &[(&str, Pubkey)]) -> LiteSVM {
    // Mirror `LiteSVM::new()` but with our feature set installed *before* builtins and
    // program-runtime environments are created (swapping it afterwards leaves the
    // environments built for the old gate state).
    let mut svm = LiteSVM::default()
        .with_feature_set(feature_set(gates))
        .with_builtins()
        .with_lamports(1_000_000u64.wrapping_mul(1_000_000_000))
        .with_sysvars()
        .with_feature_accounts()
        .with_default_programs()
        .with_sigverify(true)
        .with_blockhash_check(true);
    assert_gates(&svm, gates);
    for (name, id) in programs {
        let path = deploy_dir().join(format!("{name}.so"));
        assert!(
            path.exists(),
            "missing {} - run `cargo build-sbf` (or set SBF_OUT_DIR)",
            path.display()
        );
        check_binary(name, &path);
        svm.add_program_from_file(addr(id), &path).expect("load program");
    }
    svm
}

/// On-chain feature account state as the VM sees it (`with_feature_accounts` writes one
/// account per feature active in the VM's own feature set; inactive features have none).
pub fn feature_active(svm: &LiteSVM, feature: &solana_address::Address) -> bool {
    svm.get_account(feature).is_some_and(|a| {
        // bincode `Feature { activated_at: Option<u64> }`: tag 1 = Some.
        a.owner.to_string() == "Feature111111111111111111111111111111111111" && a.data.first() == Some(&1)
    })
}

/// Assert the VM itself (not a freshly built feature set) has the requested gate state.
pub fn assert_gates(svm: &LiteSVM, gates: Gates) {
    let on = gates == Gates::On;
    assert_eq!(feature_active(svm, &virtual_address_space_adjustments::id()), on, "[{gates:?}] vasa");
    assert_eq!(feature_active(svm, &account_data_direct_mapping::id()), on, "[{gates:?}] direct mapping");
    assert!(feature_active(svm, &enable_sbpf_v3_deployment_and_execution::id()), "[{gates:?}] sbpf v3");
}

pub fn funded(svm: &mut LiteSVM, lamports: u64) -> Keypair {
    let kp = Keypair::new();
    svm.airdrop(&kp.pubkey(), lamports).expect("airdrop");
    kp
}

/// Send `ixs` signed by `signers` (first signer pays). Returns the
/// execution metadata or the failure's debug string plus logs.
pub fn send(
    svm: &mut LiteSVM,
    ixs: &[Instruction],
    signers: &[&Keypair],
) -> Result<TransactionMetadata, String> {
    svm.expire_blockhash();
    let msg = Message::new_with_blockhash(ixs, Some(&signers[0].pubkey()), &svm.latest_blockhash());
    let tx = VersionedTransaction::try_new(VersionedMessage::Legacy(msg), signers)
        .map_err(|e| format!("sign: {e:?}"))?;
    svm.send_transaction(tx).map_err(|e| {
        let logs = e.meta.logs.join("\n");
        let hint = if logs.contains("DeclaredProgramIdMismatch") {
            "\nhint: the .so was built with a different declare_id! - rebuild with `cargo build-sbf`"
        } else {
            ""
        };
        format!("{:?}\n{logs}{hint}", e.err)
    })
}

/// Like [`send`] but the tx must fail, and the error/logs must contain `needle`.
pub fn send_err(
    svm: &mut LiteSVM,
    ixs: &[Instruction],
    signers: &[&Keypair],
    needle: &str,
    ctx: &str,
) -> String {
    match send(svm, ixs, signers) {
        Ok(meta) => panic!("{ctx}: expected failure containing {needle:?}, got success\n{}", meta.logs.join("\n")),
        Err(e) => {
            assert!(e.contains(needle), "{ctx}: expected {needle:?} in error:\n{e}");
            e
        }
    }
}

fn compute_budget_id() -> Pubkey {
    "ComputeBudget111111111111111111111111111111".parse().unwrap()
}

/// `ComputeBudgetInstruction::SetComputeUnitLimit`.
pub fn cu_limit(units: u32) -> Instruction {
    let mut data = vec![2u8];
    data.extend_from_slice(&units.to_le_bytes());
    Instruction { program_id: addr(&compute_budget_id()), accounts: vec![], data }
}

/// `ComputeBudgetInstruction::RequestHeapFrame` (multiple of 1024, max 256 KiB). Only useful
/// for programs with a custom allocator; the default one is fixed at 32 KiB.
pub fn heap_frame(bytes: u32) -> Instruction {
    let mut data = vec![1u8];
    data.extend_from_slice(&bytes.to_le_bytes());
    Instruction { program_id: addr(&compute_budget_id()), accounts: vec![], data }
}

pub fn epoch(svm: &LiteSVM) -> u64 {
    svm.get_sysvar::<solana_clock::Clock>().epoch
}

pub fn set_epoch(svm: &mut LiteSVM, epoch: u64) {
    let mut clock = svm.get_sysvar::<solana_clock::Clock>();
    clock.epoch = epoch;
    clock.leader_schedule_epoch = epoch + 1;
    svm.set_sysvar(&clock);
}

/// Convert an instruction built by a program's SDK into the VM's type.
pub fn ix(i: anchor_lang::solana_program::instruction::Instruction) -> Instruction {
    Instruction {
        program_id: i.program_id.to_bytes().into(),
        accounts: i
            .accounts
            .into_iter()
            .map(|m| AccountMeta {
                pubkey: m.pubkey.to_bytes().into(),
                is_signer: m.is_signer,
                is_writable: m.is_writable,
            })
            .collect(),
        data: i.data,
    }
}

pub fn pk(a: &solana_keypair::Keypair) -> Pubkey {
    Pubkey::new_from_array(a.pubkey().to_bytes())
}

pub fn addr(p: &Pubkey) -> solana_address::Address {
    p.to_bytes().into()
}

pub fn account(svm: &LiteSVM, p: &Pubkey) -> Account {
    svm.get_account(&addr(p))
        .unwrap_or_else(|| panic!("account {p} missing"))
}

/// Account is gone (never existed, or closed to 0 lamports).
pub fn is_closed(svm: &LiteSVM, p: &Pubkey) -> bool {
    svm.get_account(&addr(p)).map_or(true, |a| a.lamports == 0)
}

pub fn balance(svm: &LiteSVM, p: &Pubkey) -> u64 {
    svm.get_balance(&addr(p)).unwrap_or(0)
}

pub fn set_account(svm: &mut LiteSVM, p: &Pubkey, owner: &Pubkey, data: Vec<u8>, extra_lamports: u64) {
    let lamports = svm.minimum_balance_for_rent_exemption(data.len()) + extra_lamports;
    svm.set_account(
        addr(p),
        Account {
            lamports,
            data,
            owner: addr(owner),
            executable: false,
            rent_epoch: 0,
        },
    )
    .expect("set_account");
}

/// Add `lamports` to an existing account without touching its data/owner.
pub fn add_lamports(svm: &mut LiteSVM, p: &Pubkey, lamports: u64) {
    let mut a = account(svm, p);
    a.lamports += lamports;
    svm.set_account(addr(p), a).expect("set_account");
}
