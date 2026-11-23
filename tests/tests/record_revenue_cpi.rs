//! `reward_distribution` revenue paths and the `rakurai_tip_manager` -> `reward_distribution`
//! CPI, under the direct-mapping gates Off and On.
//!
//! Direct-mapping-sensitive patterns covered:
//! - callee (`record_revenue*`) rewrites account data that the caller passed by reference, and
//!   the caller then edits that account's lamports (`change_tip_receiver_v2`);
//! - system-transfer CPI *into* a program-owned PDA followed by Anchor re-serializing that PDA
//!   (`settle_revenue`, `record_and_transfer`);
//! - direct lamport debits from a program-owned PDA (`claim_revenue_v1`, tip drains).
//!
//! Accounts are written straight into the VM (owner + borsh payload) so the tests
//! don't depend on the full on-chain initialisation chain.

mod common;

use {
    anchor_lang::{prelude::Pubkey, system_program, AccountDeserialize, AccountSerialize, Discriminator},
    common::*,
    litesvm::LiteSVM,
    rakurai_activation::state::RakuraiActivationAccount,
    rakurai_tip_manager::{
        sdk::{derive_record_authority_address, instruction::*, *},
        RakuraiTipAccount, RakuraiTipManagerBumps, TipManagerConfigAccount,
    },
    reward_distribution::{
        sdk::instruction::{
            claim_revenue_v1_ix, record_and_transfer_ix, record_revenue_ix, record_revenue_v1_ix,
            record_revenue_v1_with_epoch_ix, settle_revenue_ix, ClaimRevenueArgs,
            ClaimRevenueShareAccounts, RecordAndTransferAccounts, RecordAndTransferArgs,
            RecordRevenueArgs, RecordRevenueShareAccounts, RecordRevenueWithEpochArgs,
            SettleRevenueAccounts, SettleRevenueArgs,
        },
        state::*,
    },
    solana_keypair::Keypair,
};

const MAX_EPOCH_ENTRIES: u8 = 4;

// ---------------------------------------------------------------------------------------------
// Vault fixtures
// ---------------------------------------------------------------------------------------------

struct Vault {
    name: [u8; 32],
    vote: Pubkey,
    record_authority: Pubkey,
    manager_authority: Pubkey,
    commission_account: Pubkey,
    commission_bps: u16,
    bump: u8,
}

impl Vault {
    fn new(name: [u8; 32], vote: Pubkey, record_authority: Pubkey, commission_bps: u16, bump: u8) -> Self {
        Self {
            name,
            vote,
            record_authority,
            manager_authority: Pubkey::new_unique(),
            commission_account: Pubkey::new_unique(),
            commission_bps,
            bump,
        }
    }

    fn v1_bytes(&self) -> Vec<u8> {
        let acc = RevenueShareAccountV1 {
            share_kind: RevenueKind::Tip,
            name: self.name,
            validator_vote: self.vote,
            initializer: Pubkey::new_unique(),
            manager_authority: self.manager_authority,
            record_authority: self.record_authority,
            max_epoch_entries: MAX_EPOCH_ENTRIES,
            commission_bps: self.commission_bps,
            commission_account: self.commission_account,
            block_reward_conversion_enabled: true,
            ledger: RevenueLedgerV1::default(),
            deficit: 0,
            bump: self.bump,
        };
        let mut data = Vec::new();
        acc.try_serialize(&mut data).unwrap();
        data.resize(RevenueShareAccountV1::space_for(MAX_EPOCH_ENTRIES as usize), 0);
        data
    }

    fn legacy_bytes(&self) -> Vec<u8> {
        let acc = RevenueShareAccount {
            share_kind: RevenueKind::Tip,
            name: self.name,
            validator_vote: self.vote,
            initializer: Pubkey::new_unique(),
            manager_authority: self.manager_authority,
            record_authority: self.record_authority,
            max_epoch_entries: MAX_EPOCH_ENTRIES,
            commission_bps: self.commission_bps,
            commission_account: self.commission_account,
            block_reward_conversion_enabled: true,
            ledger: RevenueLedger::default(),
            bump: self.bump,
        };
        let mut data = Vec::new();
        acc.try_serialize(&mut data).unwrap();
        data.resize(RevenueShareAccount::space_for(MAX_EPOCH_ENTRIES as usize), 0);
        data
    }
}

fn decode_vault(svm: &LiteSVM, p: &Pubkey) -> RevenueShareAccountV1 {
    RevenueShareAccountV1::try_deserialize(&mut &account(svm, p).data[..]).expect("decode vault")
}

fn decode_legacy(svm: &LiteSVM, p: &Pubkey) -> RevenueShareAccount {
    RevenueShareAccount::try_deserialize(&mut &account(svm, p).data[..]).expect("decode legacy vault")
}

fn entry(v: &RevenueShareAccountV1, epoch: u64) -> EpochAmountEntryV1 {
    *v.ledger.entries.iter().find(|e| e.epoch == epoch).unwrap_or_else(|| panic!("no ledger row for epoch {epoch}"))
}

/// reward_distribution-only VM with one V1 vault (named `name`) whose record authority is a
/// funded keypair.
fn rd_setup(gates: Gates, name: [u8; 32], commission_bps: u16) -> (LiteSVM, Keypair, Vault, Pubkey) {
    let rd = reward_distribution::ID;
    let mut svm = new_svm(gates, &[("reward_distribution", rd)]);
    let record_auth = funded(&mut svm, 10_000_000_000);
    let vote = Pubkey::new_unique();
    let (addr_, bump) = reward_distribution::sdk::derive_tip_collection_account_v1_address(&rd, &name, &vote);
    let vault = Vault::new(name, vote, pk(&record_auth), commission_bps, bump);
    set_account(&mut svm, &addr_, &rd, vault.v1_bytes(), 0);
    (svm, record_auth, vault, addr_)
}

fn record_v1(vault: Pubkey, auth: &Keypair, amount: u64) -> solana_instruction::Instruction {
    ix(record_revenue_v1_ix(
        reward_distribution::ID,
        RecordRevenueArgs { amount },
        RecordRevenueShareAccounts { revenue_share_account: vault, record_authority: pk(auth) },
    ))
}

fn claim_v1(vault: Pubkey, v: &Vault, validator_identity: Pubkey, epoch: u64) -> solana_instruction::Instruction {
    ix(claim_revenue_v1_ix(
        reward_distribution::ID,
        ClaimRevenueArgs { epoch },
        ClaimRevenueShareAccounts {
            revenue_share_account: vault,
            commission_account: v.commission_account,
            validator_identity,
            manager_authority: v.manager_authority,
        },
    ))
}

// ---------------------------------------------------------------------------------------------
// reward_distribution, called directly
// ---------------------------------------------------------------------------------------------

#[test]
fn record_revenue_v1_direct() {
    for gates in ALL_GATES {
        let ctx = format!("[{gates:?}] record_revenue_v1");
        let (mut svm, record_auth, _, vault) = rd_setup(gates, [7u8; 32], 0);

        for amount in [1_000u64, 2_500] {
            send(&mut svm, &[record_v1(vault, &record_auth, amount)], &[&record_auth])
                .unwrap_or_else(|e| panic!("{ctx}: {e}"));
        }
        let acc = account(&svm, &vault);
        assert_eq!(acc.data.len(), RevenueShareAccountV1::space_for(MAX_EPOCH_ENTRIES as usize));
        let v = decode_vault(&svm, &vault);
        assert_eq!(v.ledger.entries.len(), 1, "{ctx}: one epoch row");
        assert_eq!(v.ledger.entries[0].amount, 3_500, "{ctx}: accumulated amount");
        assert_eq!(v.ledger.entries[0].transferred_amount, 0, "{ctx}: non-Rakurai: no auto credit");

        // Wrong signer must be rejected, and must leave the ledger untouched.
        let stranger = funded(&mut svm, 1_000_000_000);
        let before = account(&svm, &vault);
        send_err(&mut svm, &[record_v1(vault, &stranger, 1)], &[&stranger], "Unauthorized", &ctx);
        assert_eq!(account(&svm, &vault), before, "{ctx}: untouched");

        // amount = 0 is a no-op.
        send(&mut svm, &[record_v1(vault, &record_auth, 0)], &[&record_auth]).unwrap();
        assert_eq!(account(&svm, &vault).data, before.data, "{ctx}: zero amount no-op");
    }
}

/// Ledger is a fixed-capacity in-place structure: filling it, then evicting the oldest unclaimed
/// epoch into `deficit`, rewrites the account data without any realloc.
#[test]
fn record_revenue_v1_epoch_rollover_and_eviction() {
    for gates in ALL_GATES {
        let ctx = format!("[{gates:?}] ledger rollover");
        let (mut svm, record_auth, _, vault) = rd_setup(gates, [7u8; 32], 0);
        let len = account(&svm, &vault).data.len();
        let e0 = epoch(&svm) + 10;

        for i in 0..MAX_EPOCH_ENTRIES as u64 {
            set_epoch(&mut svm, e0 + i);
            send(&mut svm, &[record_v1(vault, &record_auth, 100 * (i + 1))], &[&record_auth])
                .unwrap_or_else(|e| panic!("{ctx}: epoch {i}: {e}"));
        }
        let v = decode_vault(&svm, &vault);
        assert_eq!(v.ledger.entries.len(), MAX_EPOCH_ENTRIES as usize, "{ctx}: full");
        assert_eq!(v.deficit, 0);

        // One more epoch: oldest (e0, amount 100, nothing transferred) is evicted into deficit.
        set_epoch(&mut svm, e0 + MAX_EPOCH_ENTRIES as u64);
        send(&mut svm, &[record_v1(vault, &record_auth, 999)], &[&record_auth])
            .unwrap_or_else(|e| panic!("{ctx}: evicting record: {e}"));
        let v = decode_vault(&svm, &vault);
        assert_eq!(v.ledger.entries.len(), MAX_EPOCH_ENTRIES as usize, "{ctx}: still full");
        assert!(!v.ledger.entries.iter().any(|e| e.epoch == e0), "{ctx}: oldest evicted");
        assert_eq!(entry(&v, e0 + MAX_EPOCH_ENTRIES as u64).amount, 999, "{ctx}: new row");
        assert_eq!(v.deficit, 100, "{ctx}: evicted unpaid amount booked as deficit");
        assert_eq!(account(&svm, &vault).data.len(), len, "{ctx}: no realloc");

        // record_revenue_v1_with_epoch: back-dating into an existing row is fine, future is not.
        let back = e0 + 1;
        send(
            &mut svm,
            &[ix(record_revenue_v1_with_epoch_ix(
                reward_distribution::ID,
                RecordRevenueWithEpochArgs { epoch: back, amount: 5 },
                RecordRevenueShareAccounts { revenue_share_account: vault, record_authority: pk(&record_auth) },
            ))],
            &[&record_auth],
        )
        .unwrap_or_else(|e| panic!("{ctx}: back-dated: {e}"));
        assert_eq!(entry(&decode_vault(&svm, &vault), back).amount, 205, "{ctx}: back-dated add");
        let future = epoch(&svm) + 1;
        send_err(
            &mut svm,
            &[ix(record_revenue_v1_with_epoch_ix(
                reward_distribution::ID,
                RecordRevenueWithEpochArgs { epoch: future, amount: 5 },
                RecordRevenueShareAccounts { revenue_share_account: vault, record_authority: pk(&record_auth) },
            ))],
            &[&record_auth],
            "FutureEpochNotAllowed",
            &ctx,
        );
    }
}

/// System-transfer CPI into the vault PDA, then Anchor re-serializes the same PDA; finally the
/// claim debits the PDA's lamports directly.
#[test]
fn settle_then_claim_revenue_v1() {
    for gates in ALL_GATES {
        let ctx = format!("[{gates:?}] settle+claim");
        let (mut svm, record_auth, v, vault) = rd_setup(gates, [7u8; 32], 1_500);
        let manager = funded(&mut svm, 1_000_000_000);
        // Re-key the vault's manager to a keypair we hold.
        let v = Vault { manager_authority: pk(&manager), ..v };
        let mut data = account(&svm, &vault);
        data.data = v.v1_bytes();
        svm.set_account(addr(&vault), data).unwrap();

        let e = epoch(&svm);
        let amount = 1_000_000u64;
        send(&mut svm, &[record_v1(vault, &record_auth, amount)], &[&record_auth]).unwrap();

        let payer = funded(&mut svm, 10_000_000_000);
        let vault_before = account(&svm, &vault).lamports;
        let payer_before = balance(&svm, &pk(&payer));
        send(
            &mut svm,
            &[ix(settle_revenue_ix(
                reward_distribution::ID,
                SettleRevenueArgs { epoch: e, amount },
                SettleRevenueAccounts { revenue_share_account: vault, payer: pk(&payer), system_program: system_program::ID },
            ))],
            &[&payer],
        )
        .unwrap_or_else(|err| panic!("{ctx}: settle: {err}"));
        assert_eq!(account(&svm, &vault).lamports, vault_before + amount, "{ctx}: vault funded by CPI");
        assert_eq!(balance(&svm, &pk(&payer)), payer_before - amount - 5_000, "{ctx}: payer debited");
        let row = entry(&decode_vault(&svm, &vault), e);
        assert_eq!((row.amount, row.transferred_amount), (amount, amount), "{ctx}: ledger after settle");

        // Same-epoch claim is premature.
        let validator = Pubkey::new_unique();
        send_err(&mut svm, &[claim_v1(vault, &v, validator, e)], &[&manager], "PrematureRevenueClaim", &ctx);

        set_epoch(&mut svm, e + 1);
        // Recipients must already be rent-exempt (sub-rent credits to empty accounts are rejected).
        svm.airdrop(&addr(&v.commission_account), 1_000_000_000).unwrap();
        svm.airdrop(&addr(&validator), 1_000_000_000).unwrap();
        let comm_before = balance(&svm, &v.commission_account);
        let val_before = balance(&svm, &validator);
        send(&mut svm, &[claim_v1(vault, &v, validator, e)], &[&manager])
            .unwrap_or_else(|err| panic!("{ctx}: claim: {err}"));
        let commission = amount * 1_500 / 10_000;
        assert_eq!(balance(&svm, &v.commission_account), comm_before + commission, "{ctx}: commission");
        assert_eq!(balance(&svm, &validator), val_before + amount - commission, "{ctx}: validator share");
        assert_eq!(account(&svm, &vault).lamports, vault_before, "{ctx}: vault back to rent");
        let after = decode_vault(&svm, &vault);
        assert!(entry(&after, e).claimed, "{ctx}: marked claimed");
        assert_eq!(after.deficit, 0, "{ctx}: fully paid, no deficit");

        // Double claim / settling a claimed epoch are rejected.
        send_err(&mut svm, &[claim_v1(vault, &v, validator, e)], &[&manager], "EpochAlreadyClaimed", &ctx);
        send_err(
            &mut svm,
            &[ix(settle_revenue_ix(
                reward_distribution::ID,
                SettleRevenueArgs { epoch: e, amount: 1 },
                SettleRevenueAccounts { revenue_share_account: vault, payer: pk(&payer), system_program: system_program::ID },
            ))],
            &[&payer],
            "EpochAlreadyClaimed",
            &ctx,
        );
    }
}

/// Underfunded claim: pays what's on the vault and books the shortfall as deficit.
#[test]
fn claim_revenue_v1_underfunded_books_deficit() {
    for gates in ALL_GATES {
        let ctx = format!("[{gates:?}] underfunded claim");
        let (mut svm, record_auth, v, vault) = rd_setup(gates, [7u8; 32], 0);
        let manager = funded(&mut svm, 1_000_000_000);
        let v = Vault { manager_authority: pk(&manager), ..v };
        let mut a = account(&svm, &vault);
        a.data = v.v1_bytes();
        svm.set_account(addr(&vault), a).unwrap();

        let e = epoch(&svm);
        send(&mut svm, &[record_v1(vault, &record_auth, 1_000_000)], &[&record_auth]).unwrap();
        // Plain deposit (no settle) of 40%.
        add_lamports(&mut svm, &vault, 400_000);
        set_epoch(&mut svm, e + 1);
        let validator = Pubkey::new_unique();
        svm.airdrop(&addr(&validator), 1_000_000_000).unwrap();
        send(&mut svm, &[claim_v1(vault, &v, validator, e)], &[&manager])
            .unwrap_or_else(|err| panic!("{ctx}: claim: {err}"));
        assert_eq!(balance(&svm, &validator), 1_000_000_000 + 400_000, "{ctx}: paid what was there");
        let after = decode_vault(&svm, &vault);
        assert_eq!(after.deficit, 600_000, "{ctx}: shortfall -> deficit");
        assert_exact_rent_v(&svm, &vault, &ctx);
    }
}

fn assert_exact_rent_v(svm: &LiteSVM, p: &Pubkey, ctx: &str) {
    let a = account(svm, p);
    assert_eq!(a.lamports, svm.minimum_balance_for_rent_exemption(a.data.len()), "{ctx}: vault at rent");
}

/// `record_and_transfer`: ledger mutation, then a system-transfer CPI into the same PDA, then
/// `credit_transferred` on the (already re-mapped) account - all in one instruction.
#[test]
fn record_and_transfer_single_ix() {
    for gates in ALL_GATES {
        let ctx = format!("[{gates:?}] record_and_transfer");
        let (mut svm, record_auth, _, vault) = rd_setup(gates, [7u8; 32], 0);
        let payer = funded(&mut svm, 10_000_000_000);
        let e = epoch(&svm);
        let rat = |amount: u64, epoch: u64| {
            ix(record_and_transfer_ix(
                reward_distribution::ID,
                RecordAndTransferArgs { epoch, amount },
                RecordAndTransferAccounts {
                    revenue_share_account: vault,
                    record_authority: pk(&record_auth),
                    payer: pk(&payer),
                    system_program: system_program::ID,
                },
            ))
        };
        let before = account(&svm, &vault).lamports;
        send(&mut svm, &[rat(700, e), rat(300, e)], &[&payer, &record_auth])
            .unwrap_or_else(|err| panic!("{ctx}: {err}"));
        assert_eq!(account(&svm, &vault).lamports, before + 1_000, "{ctx}: lamports");
        let row = entry(&decode_vault(&svm, &vault), e);
        assert_eq!((row.amount, row.transferred_amount), (1_000, 1_000), "{ctx}: ledger");

        send_err(&mut svm, &[rat(0, e)], &[&payer, &record_auth], "RewardsTooLow", &ctx);
        send_err(&mut svm, &[rat(1, e + 1)], &[&payer, &record_auth], "FutureEpochNotAllowed", &ctx);
    }
}

#[test]
fn legacy_record_revenue_direct() {
    for gates in ALL_GATES {
        let ctx = format!("[{gates:?}] legacy record_revenue");
        let rd = reward_distribution::ID;
        let mut svm = new_svm(gates, &[("reward_distribution", rd)]);
        let auth = funded(&mut svm, 1_000_000_000);
        let vote = Pubkey::new_unique();
        let (vault, bump) = reward_distribution::sdk::derive_tip_collection_account_address(&rd, &[3u8; 32], &vote);
        set_account(&mut svm, &vault, &rd, Vault::new([3u8; 32], vote, pk(&auth), 0, bump).legacy_bytes(), 0);
        let rec = |amount| {
            ix(record_revenue_ix(
                rd,
                RecordRevenueArgs { amount },
                RecordRevenueShareAccounts { revenue_share_account: vault, record_authority: pk(&auth) },
            ))
        };
        send(&mut svm, &[rec(10), rec(32)], &[&auth]).unwrap_or_else(|e| panic!("{ctx}: {e}"));
        let v = decode_legacy(&svm, &vault);
        assert_eq!(v.ledger.entries.len(), 1);
        assert_eq!(v.ledger.entries[0].amount, 42, "{ctx}: amount");
    }
}

// ---------------------------------------------------------------------------------------------
// rakurai_tip_manager -> reward_distribution CPI
// ---------------------------------------------------------------------------------------------

struct Tm {
    svm: LiteSVM,
    gates: Gates,
    signer: Keypair,
    authority: Keypair,
    record_authority: Pubkey,
    config: Pubkey,
    tip_pdas: Vec<(Pubkey, u8)>,
    client_commission_account: Pubkey,
    new_receiver: Pubkey,
    raa: Pubkey,
}

const TIP_EACH: u64 = 1_000_000;
const CLIENT_BPS: u64 = 1_000;

impl Tm {
    /// Tip manager config pointing at `old_receiver` (created by `make_old`), 8 tip accounts
    /// holding `tip_each` lamports above rent, an enabled/disabled activation account for the
    /// signer, and the new Rakurai TCAV1 for a fresh vote (10% commission).
    fn new(gates: Gates, tip_each: u64, raa_enabled: bool, make_old: impl FnOnce(&mut LiteSVM, Pubkey) -> Pubkey) -> (Self, Pubkey) {
        let rd = reward_distribution::ID;
        let tm = rakurai_tip_manager::ID;
        let mut svm = new_svm(gates, &[("reward_distribution", rd), ("rakurai_tip_manager", tm)]);
        let signer = funded(&mut svm, 10_000_000_000);
        let authority = funded(&mut svm, 10_000_000_000);
        let (record_authority, _) = derive_record_authority_address(&tm);
        let old_receiver = make_old(&mut svm, record_authority);

        let new_vote = Pubkey::new_unique();
        let (new_receiver, new_bump) = derive_rakurai_tip_collection_v1_address(&rd, &new_vote);
        set_account(
            &mut svm,
            &new_receiver,
            &rd,
            Vault::new(RAKURAI_REVENUE_NAME, new_vote, record_authority, 1_000, new_bump).v1_bytes(),
            0,
        );

        let tip_pdas = derive_rakurai_tip_payment_account_pdas(&tm);
        let (config, config_bump) = derive_rakurai_tip_manager_config_account_address(&tm);
        let client_commission_account = Pubkey::new_unique();
        let cfg = TipManagerConfigAccount {
            authority: pk(&authority),
            validator_tip_receiver_account: old_receiver,
            client_commission_account,
            client_commission_bps: CLIENT_BPS,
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
        for (p, _) in &tip_pdas {
            set_account(&mut svm, p, &tm, RakuraiTipAccount::DISCRIMINATOR.to_vec(), tip_each);
        }
        svm.airdrop(&addr(&client_commission_account), 1_000_000_000).unwrap();

        let activation = rakurai_activation::ID;
        let (raa, raa_bump) =
            Pubkey::find_program_address(&[RakuraiActivationAccount::SEED, pk(&signer).as_ref()], &activation);
        let mut raa_data = Vec::new();
        RakuraiActivationAccount {
            is_enabled: raa_enabled,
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

        (
            Self { svm, gates, signer, authority, record_authority, config, tip_pdas, client_commission_account, new_receiver, raa },
            old_receiver,
        )
    }

    fn ctx(&self, what: &str) -> String {
        format!("[{:?}] {what}", self.gates)
    }

    fn change_tip_receiver_v2(&self, old_receiver: Pubkey) -> solana_instruction::Instruction {
        let p = &self.tip_pdas;
        ix(change_tip_receiver_v2_ix(
            rakurai_tip_manager::ID,
            ChangeTipReceiverV2Args,
            ChangeTipReceiverV2Accounts {
                tip_manager_config: self.config,
                old_tip_receiver: old_receiver,
                new_tip_receiver: self.new_receiver,
                client_commission_account: self.client_commission_account,
                rakurai_tip_account_0: p[0].0,
                rakurai_tip_account_1: p[1].0,
                rakurai_tip_account_2: p[2].0,
                rakurai_tip_account_3: p[3].0,
                rakurai_tip_account_4: p[4].0,
                rakurai_tip_account_5: p[5].0,
                rakurai_tip_account_6: p[6].0,
                rakurai_tip_account_7: p[7].0,
                signer: pk(&self.signer),
                record_authority: self.record_authority,
                rakurai_activation_account: self.raa,
                reward_distribution_program: reward_distribution::ID,
            },
        ))
    }

    fn send_signer(&mut self, ixs: &[solana_instruction::Instruction]) -> Result<litesvm::types::TransactionMetadata, String> {
        let s = self.signer.insecure_clone();
        send(&mut self.svm, ixs, &[&s])
    }

    fn tip_rent(&self) -> u64 {
        self.svm.minimum_balance_for_rent_exemption(RakuraiTipAccount::SIZE)
    }

    fn assert_tips_drained(&self, ctx: &str) {
        for (p, _) in &self.tip_pdas {
            assert_eq!(account(&self.svm, p).lamports, self.tip_rent(), "{ctx}: tip account drained to rent");
        }
    }

    fn assert_rotated(&self, ctx: &str) {
        let cfg = TipManagerConfigAccount::try_deserialize(&mut &account(&self.svm, &self.config).data[..]).unwrap();
        assert_eq!(cfg.validator_tip_receiver_account, self.new_receiver, "{ctx}: receiver rotated");
        assert_eq!(cfg.client_commission_bps, 1_000, "{ctx}: commission synced from new receiver");
    }
}

fn fees(total: u64) -> (u64, u64) {
    let client = total * CLIENT_BPS / 10_000;
    (client, total - client)
}

const REWARD_DISTRIBUTION_INVOKE: &str = "Program A37zgM34Q43gKAxBWQ9zSbQRRhjPqGK8jM49H7aWqNVB invoke [2]";

fn old_v1(name: [u8; 32], record_authority_override: Option<Pubkey>) -> impl FnOnce(&mut LiteSVM, Pubkey) -> Pubkey {
    move |svm, record_authority| {
        let rd = reward_distribution::ID;
        let vote = Pubkey::new_unique();
        let (p, bump) = reward_distribution::sdk::derive_tip_collection_account_v1_address(&rd, &name, &vote);
        let auth = record_authority_override.unwrap_or(record_authority);
        set_account(svm, &p, &rd, Vault::new(name, vote, auth, 0, bump).v1_bytes(), 0);
        p
    }
}

#[test]
fn change_tip_receiver_v2_records_via_cpi() {
    for gates in ALL_GATES {
        let (mut t, old) = Tm::new(gates, TIP_EACH, true, old_v1([9u8; 32], None));
        let ctx = t.ctx("change_tip_receiver_v2");
        let old_before = account(&t.svm, &old).lamports;
        let client_before = balance(&t.svm, &t.client_commission_account);

        let ixs = [t.change_tip_receiver_v2(old)];
        let meta = t.send_signer(&ixs).unwrap_or_else(|e| panic!("{ctx}: {e}"));
        assert!(meta.logs.iter().any(|l| l == REWARD_DISTRIBUTION_INVOKE), "{ctx}: CPI happened");

        let (client_fee, validator_fee) = fees(TIP_EACH * 8);
        // The CPI recorded the validator share on the old receiver's ledger...
        let v = decode_vault(&t.svm, &old);
        assert_eq!(v.ledger.entries.len(), 1, "{ctx}: ledger row recorded by CPI");
        assert_eq!(v.ledger.entries[0].amount, validator_fee, "{ctx}: recorded amount");
        // ...and the lamports were paid out (caller edits callee-owned lamports after the CPI).
        assert_eq!(account(&t.svm, &old).lamports, old_before + validator_fee, "{ctx}: validator share paid");
        assert_eq!(balance(&t.svm, &t.client_commission_account), client_before + client_fee, "{ctx}: client share");
        t.assert_tips_drained(&ctx);
        t.assert_rotated(&ctx);
    }
}

/// Old receiver is the Rakurai TCAV1: the CPI auto-credits `transferred_amount`, so the drained
/// lamports are claimable on the next epoch straight off the vault.
#[test]
fn change_tip_receiver_v2_then_claim_rakurai_vault() {
    for gates in ALL_GATES {
        let mut manager = None;
        let mut vault = None;
        let (mut t, old) = Tm::new(gates, TIP_EACH, true, |svm, record_authority| {
            let rd = reward_distribution::ID;
            let vote = Pubkey::new_unique();
            let (p, bump) = derive_rakurai_tip_collection_v1_address(&rd, &vote);
            let m = funded(svm, 1_000_000_000);
            let v = Vault { manager_authority: pk(&m), ..Vault::new(RAKURAI_REVENUE_NAME, vote, record_authority, 1_000, bump) };
            set_account(svm, &p, &rd, v.v1_bytes(), 0);
            manager = Some(m);
            vault = Some(v);
            p
        });
        let (manager, v) = (manager.unwrap(), vault.unwrap());
        let ctx = t.ctx("drain + claim");
        let e = epoch(&t.svm);
        let ixs = [t.change_tip_receiver_v2(old)];
        t.send_signer(&ixs).unwrap_or_else(|err| panic!("{ctx}: drain: {err}"));
        let (_, validator_fee) = fees(TIP_EACH * 8);
        let row = entry(&decode_vault(&t.svm, &old), e);
        assert_eq!((row.amount, row.transferred_amount), (validator_fee, validator_fee), "{ctx}: auto-credited");

        set_epoch(&mut t.svm, e + 1);
        let validator = Pubkey::new_unique();
        send(&mut t.svm, &[claim_v1(old, &v, validator, e)], &[&manager])
            .unwrap_or_else(|err| panic!("{ctx}: claim: {err}"));
        // Rakurai tip vault: no commission on claim (taken at drain time).
        assert_eq!(balance(&t.svm, &validator), validator_fee, "{ctx}: full validator fee");
        assert_eq!(balance(&t.svm, &v.commission_account), 0, "{ctx}: no claim commission");
        assert_exact_rent_v(&t.svm, &old, &ctx);
    }
}

#[test]
fn change_tip_receiver_v2_records_legacy_tca_via_cpi() {
    for gates in ALL_GATES {
        let (mut t, old) = Tm::new(gates, TIP_EACH, true, |svm, record_authority| {
            let rd = reward_distribution::ID;
            let vote = Pubkey::new_unique();
            let (p, bump) = reward_distribution::sdk::derive_tip_collection_account_address(&rd, &[5u8; 32], &vote);
            set_account(svm, &p, &rd, Vault::new([5u8; 32], vote, record_authority, 0, bump).legacy_bytes(), 0);
            p
        });
        let ctx = t.ctx("legacy TCA CPI");
        let old_before = account(&t.svm, &old).lamports;
        let ixs = [t.change_tip_receiver_v2(old)];
        let meta = t.send_signer(&ixs).unwrap_or_else(|e| panic!("{ctx}: {e}"));
        assert!(meta.logs.iter().any(|l| l == REWARD_DISTRIBUTION_INVOKE), "{ctx}: CPI happened");
        let (_, validator_fee) = fees(TIP_EACH * 8);
        let v = decode_legacy(&t.svm, &old);
        assert_eq!(v.ledger.entries.len(), 1, "{ctx}: legacy ledger row");
        assert_eq!(v.ledger.entries[0].amount, validator_fee, "{ctx}: recorded");
        assert_eq!(account(&t.svm, &old).lamports, old_before + validator_fee, "{ctx}: paid");
        t.assert_tips_drained(&ctx);
        t.assert_rotated(&ctx);
    }
}

/// Old receiver not recordable (plain wallet / vault with a foreign record authority): no CPI,
/// payout still happens, data untouched.
#[test]
fn change_tip_receiver_v2_skips_cpi_for_unrecordable_receiver() {
    let cases: [(&str, Box<dyn Fn() -> Box<dyn FnOnce(&mut LiteSVM, Pubkey) -> Pubkey>>); 2] = [
        (
            "wallet",
            Box::new(|| {
                Box::new(|svm: &mut LiteSVM, _| {
                    let p = Pubkey::new_unique();
                    svm.airdrop(&addr(&p), 1_000_000_000).unwrap();
                    p
                })
            }),
        ),
        ("foreign record authority", Box::new(|| Box::new(old_v1([9u8; 32], Some(Pubkey::new_unique()))))),
    ];
    for gates in ALL_GATES {
        for (name, make) in &cases {
            let (mut t, old) = Tm::new(gates, TIP_EACH, true, make());
            let ctx = t.ctx(name);
            let before = account(&t.svm, &old);
            let ixs = [t.change_tip_receiver_v2(old)];
            let meta = t.send_signer(&ixs).unwrap_or_else(|e| panic!("{ctx}: {e}"));
            assert!(!meta.logs.iter().any(|l| l == REWARD_DISTRIBUTION_INVOKE), "{ctx}: no CPI");
            let (_, validator_fee) = fees(TIP_EACH * 8);
            let after = account(&t.svm, &old);
            assert_eq!(after.lamports, before.lamports + validator_fee, "{ctx}: still paid");
            assert_eq!(after.data, before.data, "{ctx}: data untouched");
            t.assert_tips_drained(&ctx);
            t.assert_rotated(&ctx);
        }
    }
}

#[test]
fn change_tip_receiver_v2_with_no_tips() {
    for gates in ALL_GATES {
        let (mut t, old) = Tm::new(gates, 0, true, old_v1([9u8; 32], None));
        let ctx = t.ctx("no tips");
        let before = account(&t.svm, &old);
        let ixs = [t.change_tip_receiver_v2(old)];
        let meta = t.send_signer(&ixs).unwrap_or_else(|e| panic!("{ctx}: {e}"));
        assert!(!meta.logs.iter().any(|l| l == REWARD_DISTRIBUTION_INVOKE), "{ctx}: no CPI for 0");
        let after = account(&t.svm, &old);
        assert_eq!((after.lamports, &after.data, after.owner), (before.lamports, &before.data, before.owner), "{ctx}: old receiver untouched");
        t.assert_rotated(&ctx);
    }
}

#[test]
fn change_tip_receiver_v2_rejects_disabled_or_wrong_signer() {
    for gates in ALL_GATES {
        let (mut t, old) = Tm::new(gates, TIP_EACH, false, old_v1([9u8; 32], None));
        let ctx = t.ctx("disabled RAA");
        let snapshot = |t: &Tm| {
            let mut v: Vec<_> = t.tip_pdas.iter().map(|(p, _)| account(&t.svm, p)).collect();
            v.push(account(&t.svm, &old));
            v.push(account(&t.svm, &t.config));
            v
        };
        let before = snapshot(&t);
        let (ixs, s) = ([t.change_tip_receiver_v2(old)], t.signer.insecure_clone());
        send_err(&mut t.svm, &ixs, &[&s], "RakuraiSchedulerNotEnabled", &ctx);
        assert_eq!(snapshot(&t), before, "{ctx}: nothing moved");

        // A signer without an activation account.
        let stranger = funded(&mut t.svm, 1_000_000_000);
        t.signer = stranger.insecure_clone();
        let ixs = [t.change_tip_receiver_v2(old)];
        send_err(&mut t.svm, &ixs, &[&stranger], "Unauthorized", &ctx);
        assert_eq!(snapshot(&t), before, "{ctx}: nothing moved");
    }
}

#[test]
fn change_client_drains_and_rotates() {
    for gates in ALL_GATES {
        let (mut t, old) = Tm::new(gates, TIP_EACH, true, old_v1([9u8; 32], None));
        let ctx = t.ctx("change_client");
        let new_client = Pubkey::new_unique();
        let p = t.tip_pdas.clone();
        let mk = |bps: u64, signer: Pubkey| {
            ix(change_client_ix(
                rakurai_tip_manager::ID,
                ChangeClientArgs { client_commission_bps: bps },
                ChangeClientAccounts {
                    tip_manager_config: t.config,
                    validator_tip_receiver_account: old,
                    old_client: t.client_commission_account,
                    new_client,
                    rakurai_tip_account_0: p[0].0,
                    rakurai_tip_account_1: p[1].0,
                    rakurai_tip_account_2: p[2].0,
                    rakurai_tip_account_3: p[3].0,
                    rakurai_tip_account_4: p[4].0,
                    rakurai_tip_account_5: p[5].0,
                    rakurai_tip_account_6: p[6].0,
                    rakurai_tip_account_7: p[7].0,
                    signer,
                },
            ))
        };
        let auth = t.authority.insecure_clone();
        let (bad_bps, bad_signer) = (mk(10_001, pk(&auth)), mk(500, pk(&t.signer)));
        send_err(&mut t.svm, &[bad_bps], &[&auth], "MaxCommissionBpsExceeded", &ctx);
        let s = t.signer.insecure_clone();
        assert!(send(&mut t.svm, &[bad_signer], &[&s]).is_err(), "{ctx}: non-authority rejected");

        let old_before = account(&t.svm, &old);
        let client_before = balance(&t.svm, &t.client_commission_account);
        let good = mk(500, pk(&auth));
        send(&mut t.svm, &[good], &[&auth]).unwrap_or_else(|e| panic!("{ctx}: {e}"));
        let (client_fee, validator_fee) = fees(TIP_EACH * 8);
        let old_after = account(&t.svm, &old);
        assert_eq!(old_after.lamports, old_before.lamports + validator_fee, "{ctx}: validator share");
        assert_eq!(old_after.data, old_before.data, "{ctx}: change_client never records");
        assert_eq!(balance(&t.svm, &t.client_commission_account), client_before + client_fee, "{ctx}: old client");
        t.assert_tips_drained(&ctx);
        let cfg = TipManagerConfigAccount::try_deserialize(&mut &account(&t.svm, &t.config).data[..]).unwrap();
        assert_eq!(cfg.client_commission_account, new_client, "{ctx}: client rotated");
        assert_eq!(cfg.client_commission_bps, 500, "{ctx}: bps updated");
    }
}
