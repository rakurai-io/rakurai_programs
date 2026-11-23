//! `rakurai_client_config` fixtures shared by the client-config test binaries.

use {
    super::*,
    anchor_lang::{prelude::borsh, system_program, AccountDeserialize},
    litesvm::LiteSVM,
    rakurai_client_config::{
        sdk::{instruction::*, *},
        state::{
            BlockEngineConfig, BlockEngineEntryV4, Config, ConfigLimits, ConfigLimitsV1, ConfigV4,
            GlobalConfig, P2cEntryV4, ValidatorConfig, ValidatorProposal,
        },
    },
};

pub const PROGRAM: &str = "rakurai_client_config";

pub fn id() -> Pubkey {
    rakurai_client_config::ID
}

/// V4 config with `n` block-engine sets and `n` P2C sets, each URL `url_len` bytes long.
pub fn config_sized(n: usize, url_len: usize) -> Config {
    let mut c = ConfigV4::empty();
    for i in 0..n {
        let be = format!("https://block-engine-{i}.example.com/");
        let p2c = format!("https://p2c-{i}.example.com/");
        c.block_engine.sets.push(BlockEngineEntryV4 {
            name: name_from_str(&format!("be{i}")),
            url: BlockEngineConfig {
                url: format!("{be}{}", "x".repeat(url_len.saturating_sub(be.len()))),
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
            url: format!("{p2c}{}", "y".repeat(url_len.saturating_sub(p2c.len()))),
            mev: true,
            resell: false,
            enable_tpu_p2c_update: false,
        });
    }
    Config::V4(c)
}

/// Fits default limits (256-byte URLs).
pub fn config_with(n: usize) -> Config {
    config_sized(n, 180)
}

pub fn empty_config() -> Config {
    Config::V4(ConfigV4::empty())
}

/// Absolute-cap limits: large enough for payloads that exceed one ix's realloc budget.
pub fn max_limits() -> ConfigLimits {
    ConfigLimits::V1(ConfigLimitsV1 {
        max_url_len: 1024,
        max_sets_per_section: 64,
        max_urls_per_set: 32,
        max_vp_entries_per_set: 255,
    })
}

pub fn borsh_len(c: &Config) -> usize {
    borsh::to_vec(c).unwrap().len()
}

pub fn decode_global(svm: &LiteSVM, p: &Pubkey) -> GlobalConfig {
    GlobalConfig::try_deserialize(&mut &account(svm, p).data[..]).expect("decode global")
}

pub fn decode_validator(svm: &LiteSVM, p: &Pubkey) -> ValidatorConfig {
    ValidatorConfig::try_deserialize(&mut &account(svm, p).data[..]).expect("decode validator")
}

pub fn decode_proposal(svm: &LiteSVM, p: &Pubkey) -> ValidatorProposal {
    ValidatorProposal::try_deserialize(&mut &account(svm, p).data[..]).expect("decode proposal")
}

pub fn assert_rent_exempt(svm: &LiteSVM, p: &Pubkey, ctx: &str) {
    let acc = account(svm, p);
    assert!(
        acc.lamports >= svm.minimum_balance_for_rent_exemption(acc.data.len()),
        "{ctx}: {p} not rent exempt"
    );
}

/// Account holds exactly the rent minimum for its length (no leaked / stuck lamports).
pub fn assert_exact_rent(svm: &LiteSVM, p: &Pubkey, ctx: &str) {
    let acc = account(svm, p);
    assert_eq!(
        acc.lamports,
        svm.minimum_balance_for_rent_exemption(acc.data.len()),
        "{ctx}: {p} lamports != rent minimum for {} bytes",
        acc.data.len()
    );
}

/// A VM with client_config loaded, a manager, an operator, an initialised global PDA (with
/// `limits`) and a validator PDA for a fresh vote key.
pub struct Fixture {
    pub svm: LiteSVM,
    pub gates: Gates,
    pub manager: Keypair,
    pub operator: Keypair,
    pub vote: Pubkey,
    pub global: Pubkey,
    pub validator: Pubkey,
    pub proposal: Pubkey,
}

impl Fixture {
    pub fn new(gates: Gates, limits: ConfigLimits) -> Self {
        let id = id();
        let mut svm = new_svm(gates, &[(PROGRAM, id)]);
        let manager = funded(&mut svm, 100_000_000_000);
        let operator = funded(&mut svm, 100_000_000_000);
        let vote = Pubkey::new_unique();
        let (global, _) = derive_global_config_address(&id);
        let (validator, _) = derive_validator_config_address(&id, &vote);
        let (proposal, _) = derive_validator_proposal_address(&id, &vote);
        let mut f = Self { svm, gates, manager, operator, vote, global, validator, proposal };
        let sys = system_program::ID;
        let ixs = [
            ix(init_global_ix(
                id,
                InitGlobalArgs { config: empty_config(), limits },
                InitGlobalAccounts { manager: pk(&f.manager), global, system_program: sys },
            )),
            ix(init_validator_ix(
                id,
                InitValidatorArgs { operator: pk(&f.operator) },
                InitValidatorAccounts {
                    manager: pk(&f.manager),
                    vote,
                    global,
                    validator,
                    system_program: sys,
                },
            )),
        ];
        f.send_manager(&ixs).unwrap_or_else(|e| panic!("[{gates:?}] fixture setup: {e}"));
        f
    }

    pub fn ctx(&self, what: &str) -> String {
        format!("[{:?}] {what}", self.gates)
    }

    pub fn send_manager(&mut self, ixs: &[solana_instruction::Instruction]) -> Result<litesvm::types::TransactionMetadata, String> {
        let m = self.manager.insecure_clone();
        send(&mut self.svm, ixs, &[&m])
    }

    pub fn send_operator(&mut self, ixs: &[solana_instruction::Instruction]) -> Result<litesvm::types::TransactionMetadata, String> {
        let o = self.operator.insecure_clone();
        send(&mut self.svm, ixs, &[&o])
    }

    pub fn update_global(&self, config: Config) -> solana_instruction::Instruction {
        ix(update_global_ix(
            id(),
            UpdateGlobalArgs { config },
            UpdateGlobalAccounts {
                manager: pk(&self.manager),
                global: self.global,
                system_program: system_program::ID,
            },
        ))
    }

    pub fn update_global_limits(&self, limits: ConfigLimits) -> solana_instruction::Instruction {
        ix(update_global_limits_ix(
            id(),
            UpdateGlobalLimitsArgs { limits },
            UpdateGlobalLimitsAccounts { manager: pk(&self.manager), global: self.global },
        ))
    }

    pub fn update_validator(&self, config: Config) -> solana_instruction::Instruction {
        ix(update_validator_ix(
            id(),
            UpdateValidatorArgs { config },
            UpdateValidatorAccounts {
                manager: pk(&self.manager),
                vote: self.vote,
                global: self.global,
                validator: self.validator,
                system_program: system_program::ID,
            },
        ))
    }

    pub fn init_proposal(&self, config: Config) -> solana_instruction::Instruction {
        ix(init_proposal_ix(
            id(),
            InitProposalArgs { config },
            InitProposalAccounts {
                operator: pk(&self.operator),
                vote: self.vote,
                validator: self.validator,
                proposal: self.proposal,
                system_program: system_program::ID,
            },
        ))
    }

    pub fn update_proposal(&self, config: Config) -> solana_instruction::Instruction {
        ix(update_proposal_ix(
            id(),
            UpdateProposalArgs { config },
            UpdateProposalAccounts {
                operator: pk(&self.operator),
                vote: self.vote,
                validator: self.validator,
                proposal: self.proposal,
                system_program: system_program::ID,
            },
        ))
    }

    pub fn approve_proposal(&self) -> solana_instruction::Instruction {
        ix(approve_proposal_ix(
            id(),
            ApproveProposalAccounts {
                manager: pk(&self.manager),
                operator: pk(&self.operator),
                vote: self.vote,
                global: self.global,
                validator: self.validator,
                proposal: self.proposal,
                system_program: system_program::ID,
            },
        ))
    }

    pub fn reject_proposal(&self) -> solana_instruction::Instruction {
        ix(reject_proposal_ix(
            id(),
            RejectProposalAccounts {
                manager: pk(&self.manager),
                operator: pk(&self.operator),
                vote: self.vote,
                global: self.global,
                validator: self.validator,
                proposal: self.proposal,
            },
        ))
    }

    /// Raise global + validator limits to the absolute caps.
    pub fn raise_limits(&mut self) {
        let limits = max_limits();
        let ixs = [
            self.update_global_limits(limits),
            ix(update_validator_limits_ix(
                id(),
                UpdateValidatorLimitsArgs { limits },
                UpdateValidatorLimitsAccounts {
                    manager: pk(&self.manager),
                    vote: self.vote,
                    global: self.global,
                    validator: self.validator,
                },
            )),
        ];
        let ctx = self.ctx("raise limits");
        self.send_manager(&ixs).unwrap_or_else(|e| panic!("{ctx}: {e}"));
    }
}
