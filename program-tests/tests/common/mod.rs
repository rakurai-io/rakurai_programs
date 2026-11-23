//! Shared LiteSVM helpers: feature-gate modes, program loading, tx plumbing.
#![allow(dead_code)]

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
    std::path::PathBuf,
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

fn deploy_dir() -> PathBuf {
    std::env::var_os("SBF_OUT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../target/deploy"))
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
    // Sanity: make sure the gates really are what the test asked for.
    let fs = feature_set(gates);
    assert_eq!(
        fs.is_active(&virtual_address_space_adjustments::id()),
        gates == Gates::On
    );
    assert_eq!(
        fs.is_active(&account_data_direct_mapping::id()),
        gates == Gates::On
    );
    for (name, id) in programs {
        let path = deploy_dir().join(format!("{name}.so"));
        assert!(
            path.exists(),
            "missing {} - run `cargo build-sbf` (or set SBF_OUT_DIR)",
            path.display()
        );
        svm.add_program_from_file(*id, &path).expect("load program");
    }
    svm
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
    svm.send_transaction(tx)
        .map_err(|e| format!("{:?}\n{}", e.err, e.meta.logs.join("\n")))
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
