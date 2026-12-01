use {
    anchor_lang::{solana_program::system_program, AnchorSerialize},
    clap::{Args, Parser, Subcommand},
    rakurai_cli::{
        normalize_to_url_if_moniker, parse_keypair, parse_pubkey, sign_and_send_instructions,
        sign_and_send_transaction,
        validator::{
            display_effective, display_global_config, display_proposal, display_validator_config,
            get_global_config, get_proposal, get_validator_config, load_config_from_file,
            maybe_dump_config, parse_vote, proposal_exists, try_get_validator_config,
        },
    },
    rakurai_client_config::sdk::{
        derive_global_config_address, derive_global_staging_address,
        derive_proposal_staging_address, derive_validator_config_address,
        derive_validator_proposal_address, derive_validator_staging_address,
        instruction::{
            abort_global_staging_ix, abort_proposal_staging_ix, abort_validator_staging_ix,
            approve_proposal_ix, close_global_ix, close_validator_ix, commit_global_staging_ix,
            commit_proposal_staging_ix, commit_validator_staging_ix, init_global_ix,
            init_global_staging_ix, init_proposal_ix, init_proposal_staging_ix, init_validator_ix,
            init_validator_staging_ix, migrate_global_to_v3_ix, migrate_global_to_v4_ix, migrate_global_to_v5_ix,
            migrate_proposal_to_v3_ix, migrate_proposal_to_v4_ix, migrate_proposal_to_v5_ix,
            migrate_validator_to_v3_ix,
            migrate_validator_to_v4_ix, migrate_validator_to_v5_ix, reject_proposal_ix, set_operator_ix, update_global_ix,
            update_global_limits_ix, update_proposal_ix, update_validator_ix,
            update_validator_limits_ix, write_global_staging_ix, write_proposal_staging_ix,
            write_validator_staging_ix, AbortGlobalStagingAccounts, AbortProposalStagingAccounts,
            AbortValidatorStagingAccounts, ApproveProposalAccounts, CloseGlobalAccounts,
            CloseValidatorAccounts, GlobalStagingAccounts, InitGlobalAccounts, InitGlobalArgs,
            InitProposalAccounts, InitProposalArgs, InitValidatorAccounts, InitValidatorArgs,
            ProposalStagingAccounts, RejectProposalAccounts, SetOperatorAccounts, SetOperatorArgs,
            StagingChunkArgs, StagingLenArgs, UpdateGlobalAccounts, UpdateGlobalArgs,
            UpdateGlobalLimitsAccounts, UpdateGlobalLimitsArgs, UpdateProposalAccounts,
            UpdateProposalArgs, UpdateValidatorAccounts, UpdateValidatorArgs,
            UpdateValidatorLimitsAccounts, UpdateValidatorLimitsArgs, ValidatorStagingAccounts,
        },
        Config, ConfigLimits, ConfigLimitsV1, ConfigV5,
    },
    solana_rpc_client::rpc_client::RpcClient,
    solana_commitment_config::CommitmentConfig,
    solana_sdk::{instruction::Instruction, pubkey::Pubkey, signature::Signer},
    std::sync::Arc,
};

const DEFAULT_PROGRAM_ID: &str = "FcTL7Mnq1RcstcYUk39ph2DzdVPNFyWh1EnrqCocXhhh";
/// Borsh payload larger than this uses staging (legacy tx packet ~1232 raw bytes).
const DIRECT_UPDATE_MAX_BYTES: usize = 800;
const STAGING_CHUNK_BYTES: usize = 640;

#[derive(Parser)]
#[command(
    name = "rakurai-client-config",
    version,
    about = "Configure validator block-engine, P2C, and virtual-priority on-chain",
    long_about = "CLI for the rakurai_client_config program.\n\n\
        Configures per-validator:\n  \
        • block_engine — bundle submission endpoints and rate limits\n  \
        • p2c — post-pack confirmation (gRPC) endpoints\n  \
        • virtual_priority — account pubkey → priority multiplier\n\n\
        Account layers:\n  \
        • global — network-wide defaults (manager)\n  \
        • validator — live per-vote PDA (manager)\n  \
        • proposal — operator draft → manager approve/reject\n\n\
        Config payloads are JSON files (see cli/client_config.md)."
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,

    #[arg(short, long, global = true, default_value = "~/.config/solana/id.json")]
    keypair: String,

    #[arg(
        short,
        long,
        global = true,
        default_value = "t",
        value_parser = normalize_to_url_if_moniker
    )]
    url: String,

    #[arg(
        short,
        long,
        global = true,
        default_value = DEFAULT_PROGRAM_ID,
        value_parser = parse_pubkey
    )]
    program_id: Pubkey,
}

#[derive(Subcommand)]
enum Commands {
    /// Singleton global config PDA
    Global {
        #[command(subcommand)]
        command: GlobalCmd,
    },
    /// Per-vote live validator config PDA
    Validator {
        #[command(subcommand)]
        command: ValidatorCmd,
    },
    /// Per-vote proposal PDA (operator suggest → manager approve)
    Proposal {
        #[command(subcommand)]
        command: ProposalCmd,
    },
    /// Show effective config: validator PDA if present, otherwise global
    Union(UnionArgs),
}

#[derive(Subcommand)]
enum GlobalCmd {
    /// Create global config (signer becomes manager)
    Init(InitGlobalCliArgs),
    /// Replace global config payload (manager-only; reallocs). Large payloads use staging.
    Update(ConfigFileArgs),
    /// Update global size caps (manager-only)
    SetLimits(LimitsArgs),
    /// Rewrite V2 global payload to V3 (global TPU flag → per P2C URL)
    MigrateToV3,
    /// Rewrite V2/V3 global payload to V4 (single URL + optional mev/resell/tpu)
    MigrateToV4,
    /// Rewrite V2/V3/V4 global payload to V5 (adds per-URL tpu_leader, default off)
    MigrateToV5,
    /// Fetch and print global config. Optionally dump payload JSON with `--config-file`.
    Show(ShowDumpArgs),
    /// Close global config PDA and reclaim rent (manager-only)
    Close,
}

#[derive(Subcommand)]
enum ValidatorCmd {
    /// Create validator PDA, copying current global config + limits
    Init(ValidatorInitArgs),
    /// Replace validator overlay. Large payloads use ephemeral staging automatically.
    Update(ValidatorUpdateArgs),
    /// Update this vote's size caps (manager-only; used by proposals)
    SetLimits(ValidatorLimitsArgs),
    /// Set operator who may propose (manager-only)
    SetOperator(SetOperatorCliArgs),
    /// Rewrite V2 validator payload to V3 (global TPU flag → per P2C URL)
    MigrateToV3(VoteArgs),
    /// Rewrite V2/V3 validator payload to V4
    MigrateToV4(VoteArgs),
    /// Rewrite V2/V3/V4 validator payload to V5
    MigrateToV5(VoteArgs),
    /// Fetch and print validator config. Optionally dump payload JSON with `--config-file`.
    Show(ShowVoteArgs),
    /// Close validator config PDA and reclaim rent (manager-only)
    Close(VoteArgs),
}

#[derive(Subcommand)]
enum ProposalCmd {
    /// Create or update proposal (operator keypair). Init if missing, else update.
    Submit(ProposalSubmitArgs),
    /// Rewrite V2 proposal payload to V3 (global TPU flag → per P2C URL)
    MigrateToV3(VoteArgs),
    /// Rewrite V2/V3 proposal payload to V4
    MigrateToV4(VoteArgs),
    /// Rewrite V2/V3/V4 proposal payload to V5
    MigrateToV5(VoteArgs),
    /// Fetch and print pending proposal. Optionally dump payload JSON with `--config-file`.
    Show(ShowVoteArgs),
    /// Copy proposal → live validator config and close proposal (manager)
    Approve(VoteArgs),
    /// Close proposal without changing live config (manager)
    Reject(VoteArgs),
}

#[derive(Args)]
struct ConfigFileArgs {
    /// Path to JSON config (ConfigV5). Omit for empty sets.
    #[arg(long)]
    config_file: Option<String>,
}

#[derive(Args)]
struct InitGlobalCliArgs {
    /// Path to JSON config (ConfigV5). Omit for empty sets.
    #[arg(long)]
    config_file: Option<String>,
    #[arg(long, default_value_t = 256)]
    max_url_len: u16,
    #[arg(long, default_value_t = 16)]
    max_sets_per_section: u8,
    #[arg(long, default_value_t = 8)]
    max_urls_per_set: u8,
    #[arg(long, default_value_t = 64)]
    max_vp_entries_per_set: u8,
}

#[derive(Args)]
struct LimitsArgs {
    #[arg(long, default_value_t = 256)]
    max_url_len: u16,
    #[arg(long, default_value_t = 16)]
    max_sets_per_section: u8,
    #[arg(long, default_value_t = 8)]
    max_urls_per_set: u8,
    #[arg(long, default_value_t = 64)]
    max_vp_entries_per_set: u8,
}

#[derive(Args)]
struct ValidatorLimitsArgs {
    #[arg(long, value_parser = parse_vote)]
    vote: Pubkey,
    #[arg(long, default_value_t = 256)]
    max_url_len: u16,
    #[arg(long, default_value_t = 16)]
    max_sets_per_section: u8,
    #[arg(long, default_value_t = 8)]
    max_urls_per_set: u8,
    #[arg(long, default_value_t = 64)]
    max_vp_entries_per_set: u8,
}

#[derive(Args)]
struct VoteArgs {
    #[arg(long, value_parser = parse_vote)]
    vote: Pubkey,
}

#[derive(Args)]
struct ShowDumpArgs {
    /// Write the config payload JSON (same shape as `--config-file` on update/submit).
    #[arg(long)]
    config_file: Option<String>,
}

#[derive(Args)]
struct ShowVoteArgs {
    #[arg(long, value_parser = parse_vote)]
    vote: Pubkey,
    /// Write the config payload JSON (same shape as `--config-file` on update/submit).
    #[arg(long)]
    config_file: Option<String>,
}

#[derive(Args)]
struct ValidatorInitArgs {
    #[arg(long, value_parser = parse_vote)]
    vote: Pubkey,
    /// Operator pubkey allowed to propose. Defaults to manager keypair.
    #[arg(long, value_parser = parse_pubkey)]
    operator: Option<Pubkey>,
}

#[derive(Args)]
struct ValidatorUpdateArgs {
    #[arg(long, value_parser = parse_vote)]
    vote: Pubkey,
    #[arg(long)]
    config_file: String,
}

#[derive(Args)]
struct SetOperatorCliArgs {
    #[arg(long, value_parser = parse_vote)]
    vote: Pubkey,
    #[arg(long, value_parser = parse_pubkey)]
    operator: Pubkey,
}

#[derive(Args)]
struct ProposalSubmitArgs {
    #[arg(long, value_parser = parse_vote)]
    vote: Pubkey,
    #[arg(long)]
    config_file: String,
}

#[derive(Args)]
struct UnionArgs {
    /// Vote pubkey. If that validator PDA exists it is used; otherwise global.
    #[arg(long, value_parser = parse_vote)]
    vote: Option<Pubkey>,
    /// Write the effective config payload JSON (same shape as `--config-file` on update/submit).
    #[arg(long)]
    config_file: Option<String>,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let kp = parse_keypair(&cli.keypair)?;
    let rpc = Arc::new(RpcClient::new_with_commitment(
        cli.url,
        CommitmentConfig::confirmed(),
    ));
    match cli.command {
        Commands::Global { command } => run_global(rpc, kp, cli.program_id, command),
        Commands::Validator { command } => run_validator(rpc, kp, cli.program_id, command),
        Commands::Proposal { command } => run_proposal(rpc, kp, cli.program_id, command),
        Commands::Union(a) => run_union(rpc, cli.program_id, a),
    }
}

fn limits_from_cli(
    max_url_len: u16,
    max_sets_per_section: u8,
    max_urls_per_set: u8,
    max_vp_entries_per_set: u8,
) -> ConfigLimits {
    ConfigLimits::V1(ConfigLimitsV1 {
        max_url_len,
        max_sets_per_section,
        max_urls_per_set,
        max_vp_entries_per_set,
    })
}

fn load_or_empty(path: Option<String>) -> Result<Config, Box<dyn std::error::Error>> {
    match path {
        Some(p) => load_config_from_file(&p),
        None => Ok(Config::V5(ConfigV5::empty())),
    }
}

fn serialize_config(config: &Config) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut buf = Vec::new();
    config.serialize(&mut buf)?;
    Ok(buf)
}

fn should_use_staging(payload: &[u8]) -> bool {
    payload.len() > DIRECT_UPDATE_MAX_BYTES
}

fn send_ixs(
    rpc: Arc<RpcClient>,
    ixs: &[Instruction],
    kp: &solana_sdk::signature::Keypair,
) -> Result<(), Box<dyn std::error::Error>> {
    sign_and_send_instructions(rpc, ixs, kp)
}

fn staging_exists(rpc: &RpcClient, staging: Pubkey) -> bool {
    rpc.get_account(&staging).is_ok()
}

/// Close leftover staging before init so a prior failed upload cannot block the next one.
fn clear_global_staging_if_exists(
    rpc: Arc<RpcClient>,
    kp: &solana_sdk::signature::Keypair,
    program_id: Pubkey,
    manager: Pubkey,
    staging: Pubkey,
) -> Result<(), Box<dyn std::error::Error>> {
    if !staging_exists(&rpc, staging) {
        return Ok(());
    }
    println!("Existing global staging found at {staging} — aborting it first");
    send_ixs(
        rpc,
        &[abort_global_staging_ix(
            program_id,
            AbortGlobalStagingAccounts { manager, staging },
        )],
        kp,
    )
}

fn clear_validator_staging_if_exists(
    rpc: Arc<RpcClient>,
    kp: &solana_sdk::signature::Keypair,
    program_id: Pubkey,
    manager: Pubkey,
    vote: Pubkey,
    staging: Pubkey,
) -> Result<(), Box<dyn std::error::Error>> {
    if !staging_exists(&rpc, staging) {
        return Ok(());
    }
    println!("Existing validator staging found at {staging} — aborting it first");
    send_ixs(
        rpc,
        &[abort_validator_staging_ix(
            program_id,
            AbortValidatorStagingAccounts {
                manager,
                vote,
                staging,
            },
        )],
        kp,
    )
}

fn clear_proposal_staging_if_exists(
    rpc: Arc<RpcClient>,
    kp: &solana_sdk::signature::Keypair,
    program_id: Pubkey,
    operator: Pubkey,
    vote: Pubkey,
    staging: Pubkey,
) -> Result<(), Box<dyn std::error::Error>> {
    if !staging_exists(&rpc, staging) {
        return Ok(());
    }
    println!("Existing proposal staging found at {staging} — aborting it first");
    send_ixs(
        rpc,
        &[abort_proposal_staging_ix(
            program_id,
            AbortProposalStagingAccounts {
                operator,
                vote,
                staging,
            },
        )],
        kp,
    )
}

fn publish_global_via_staging(
    rpc: Arc<RpcClient>,
    kp: &solana_sdk::signature::Keypair,
    program_id: Pubkey,
    manager: Pubkey,
    global: Pubkey,
    payload: Vec<u8>,
) -> Result<(), Box<dyn std::error::Error>> {
    let (staging, _) = derive_global_staging_address(&program_id);
    let accounts = GlobalStagingAccounts {
        manager,
        global,
        staging,
        system_program: system_program::ID,
    };
    println!(
        "Config payload {} bytes exceeds {} — uploading via global staging {}",
        payload.len(),
        DIRECT_UPDATE_MAX_BYTES,
        staging
    );
    clear_global_staging_if_exists(rpc.clone(), kp, program_id, manager, staging)?;
    send_ixs(
        rpc.clone(),
        &[init_global_staging_ix(
            program_id,
            StagingLenArgs {
                expected_len: payload.len() as u32,
            },
            accounts,
        )],
        kp,
    )?;
    for chunk in payload.chunks(STAGING_CHUNK_BYTES) {
        send_ixs(
            rpc.clone(),
            &[write_global_staging_ix(
                program_id,
                StagingChunkArgs {
                    data: chunk.to_vec(),
                },
                accounts,
            )],
            kp,
        )?;
    }
    send_ixs(rpc, &[commit_global_staging_ix(program_id, accounts)], kp)?;
    println!("Committed global staging and closed {staging}");
    Ok(())
}

fn publish_validator_via_staging(
    rpc: Arc<RpcClient>,
    kp: &solana_sdk::signature::Keypair,
    program_id: Pubkey,
    manager: Pubkey,
    vote: Pubkey,
    global: Pubkey,
    validator: Pubkey,
    payload: Vec<u8>,
) -> Result<(), Box<dyn std::error::Error>> {
    let (staging, _) = derive_validator_staging_address(&program_id, &vote);
    let accounts = ValidatorStagingAccounts {
        manager,
        vote,
        global,
        validator,
        staging,
        system_program: system_program::ID,
    };
    println!(
        "Config payload {} bytes exceeds {} — uploading via validator staging {}",
        payload.len(),
        DIRECT_UPDATE_MAX_BYTES,
        staging
    );
    clear_validator_staging_if_exists(rpc.clone(), kp, program_id, manager, vote, staging)?;
    send_ixs(
        rpc.clone(),
        &[init_validator_staging_ix(
            program_id,
            StagingLenArgs {
                expected_len: payload.len() as u32,
            },
            accounts,
        )],
        kp,
    )?;
    for chunk in payload.chunks(STAGING_CHUNK_BYTES) {
        send_ixs(
            rpc.clone(),
            &[write_validator_staging_ix(
                program_id,
                StagingChunkArgs {
                    data: chunk.to_vec(),
                },
                accounts,
            )],
            kp,
        )?;
    }
    send_ixs(
        rpc,
        &[commit_validator_staging_ix(program_id, accounts)],
        kp,
    )?;
    println!("Committed validator staging and closed {staging}");
    Ok(())
}

fn publish_proposal_via_staging(
    rpc: Arc<RpcClient>,
    kp: &solana_sdk::signature::Keypair,
    program_id: Pubkey,
    operator: Pubkey,
    vote: Pubkey,
    validator: Pubkey,
    proposal: Pubkey,
    payload: Vec<u8>,
) -> Result<(), Box<dyn std::error::Error>> {
    let (staging, _) = derive_proposal_staging_address(&program_id, &vote);
    let accounts = ProposalStagingAccounts {
        operator,
        vote,
        validator,
        proposal,
        staging,
        system_program: system_program::ID,
    };
    println!(
        "Config payload {} bytes exceeds {} — uploading via proposal staging {}",
        payload.len(),
        DIRECT_UPDATE_MAX_BYTES,
        staging
    );
    clear_proposal_staging_if_exists(rpc.clone(), kp, program_id, operator, vote, staging)?;
    send_ixs(
        rpc.clone(),
        &[init_proposal_staging_ix(
            program_id,
            StagingLenArgs {
                expected_len: payload.len() as u32,
            },
            accounts,
        )],
        kp,
    )?;
    for chunk in payload.chunks(STAGING_CHUNK_BYTES) {
        send_ixs(
            rpc.clone(),
            &[write_proposal_staging_ix(
                program_id,
                StagingChunkArgs {
                    data: chunk.to_vec(),
                },
                accounts,
            )],
            kp,
        )?;
    }
    send_ixs(rpc, &[commit_proposal_staging_ix(program_id, accounts)], kp)?;
    println!("Committed proposal staging and closed {staging}");
    Ok(())
}

fn run_global(
    rpc: Arc<RpcClient>,
    kp: Arc<solana_sdk::signature::Keypair>,
    program_id: Pubkey,
    cmd: GlobalCmd,
) -> Result<(), Box<dyn std::error::Error>> {
    let (global, _) = derive_global_config_address(&program_id);
    let manager = kp.pubkey();
    match cmd {
        GlobalCmd::Init(a) => {
            let config = load_or_empty(a.config_file)?;
            let limits = limits_from_cli(
                a.max_url_len,
                a.max_sets_per_section,
                a.max_urls_per_set,
                a.max_vp_entries_per_set,
            );
            let ix = init_global_ix(
                program_id,
                InitGlobalArgs { config, limits },
                InitGlobalAccounts {
                    manager,
                    global,
                    system_program: system_program::ID,
                },
            );
            sign_and_send_transaction(rpc.clone(), ix, &kp)?;
            display_global_config(&get_global_config(rpc, global)?, global);
        }
        GlobalCmd::Update(a) => {
            let config = load_or_empty(a.config_file)?;
            let payload = serialize_config(&config)?;
            if should_use_staging(&payload) {
                publish_global_via_staging(rpc.clone(), &kp, program_id, manager, global, payload)?;
            } else {
                let ix = update_global_ix(
                    program_id,
                    UpdateGlobalArgs { config },
                    UpdateGlobalAccounts {
                        manager,
                        global,
                        system_program: system_program::ID,
                    },
                );
                sign_and_send_transaction(rpc.clone(), ix, &kp)?;
            }
            display_global_config(&get_global_config(rpc, global)?, global);
        }
        GlobalCmd::SetLimits(a) => {
            let limits = limits_from_cli(
                a.max_url_len,
                a.max_sets_per_section,
                a.max_urls_per_set,
                a.max_vp_entries_per_set,
            );
            let ix = update_global_limits_ix(
                program_id,
                UpdateGlobalLimitsArgs { limits },
                UpdateGlobalLimitsAccounts { manager, global },
            );
            sign_and_send_transaction(rpc.clone(), ix, &kp)?;
            display_global_config(&get_global_config(rpc, global)?, global);
        }
        GlobalCmd::MigrateToV3 => {
            let ix = migrate_global_to_v3_ix(
                program_id,
                UpdateGlobalAccounts {
                    manager,
                    global,
                    system_program: system_program::ID,
                },
            );
            sign_and_send_transaction(rpc.clone(), ix, &kp)?;
            display_global_config(&get_global_config(rpc, global)?, global);
        }
        GlobalCmd::MigrateToV4 => {
            let ix = migrate_global_to_v4_ix(
                program_id,
                UpdateGlobalAccounts {
                    manager,
                    global,
                    system_program: system_program::ID,
                },
            );
            sign_and_send_transaction(rpc.clone(), ix, &kp)?;
            display_global_config(&get_global_config(rpc, global)?, global);
        }
        GlobalCmd::MigrateToV5 => {
            let ix = migrate_global_to_v5_ix(
                program_id,
                UpdateGlobalAccounts {
                    manager,
                    global,
                    system_program: system_program::ID,
                },
            );
            sign_and_send_transaction(rpc.clone(), ix, &kp)?;
            display_global_config(&get_global_config(rpc, global)?, global);
        }
        GlobalCmd::Show(a) => {
            let cfg = get_global_config(rpc, global)?;
            display_global_config(&cfg, global);
            maybe_dump_config(&cfg.config, a.config_file.as_deref())?;
        }
        GlobalCmd::Close => {
            let ix = close_global_ix(program_id, CloseGlobalAccounts { manager, global });
            sign_and_send_transaction(rpc, ix, &kp)?;
            println!("Closed global config {global}");
        }
    }
    Ok(())
}

fn run_validator(
    rpc: Arc<RpcClient>,
    kp: Arc<solana_sdk::signature::Keypair>,
    program_id: Pubkey,
    cmd: ValidatorCmd,
) -> Result<(), Box<dyn std::error::Error>> {
    let (global, _) = derive_global_config_address(&program_id);
    let manager = kp.pubkey();
    match cmd {
        ValidatorCmd::Init(a) => {
            let (validator, _) = derive_validator_config_address(&program_id, &a.vote);
            let operator = a.operator.unwrap_or(manager);
            let ix = init_validator_ix(
                program_id,
                InitValidatorArgs { operator },
                InitValidatorAccounts {
                    manager,
                    vote: a.vote,
                    global,
                    validator,
                    system_program: system_program::ID,
                },
            );
            sign_and_send_transaction(rpc.clone(), ix, &kp)?;
            display_validator_config(&get_validator_config(rpc, validator)?, validator);
        }
        ValidatorCmd::Update(a) => {
            let (validator, _) = derive_validator_config_address(&program_id, &a.vote);
            let config = load_config_from_file(&a.config_file)?;
            let payload = serialize_config(&config)?;
            if should_use_staging(&payload) {
                publish_validator_via_staging(
                    rpc.clone(),
                    &kp,
                    program_id,
                    manager,
                    a.vote,
                    global,
                    validator,
                    payload,
                )?;
            } else {
                let ix = update_validator_ix(
                    program_id,
                    UpdateValidatorArgs { config },
                    UpdateValidatorAccounts {
                        manager,
                        vote: a.vote,
                        global,
                        validator,
                        system_program: system_program::ID,
                    },
                );
                sign_and_send_transaction(rpc.clone(), ix, &kp)?;
            }
            display_validator_config(&get_validator_config(rpc, validator)?, validator);
        }
        ValidatorCmd::SetLimits(a) => {
            let (validator, _) = derive_validator_config_address(&program_id, &a.vote);
            let limits = limits_from_cli(
                a.max_url_len,
                a.max_sets_per_section,
                a.max_urls_per_set,
                a.max_vp_entries_per_set,
            );
            let ix = update_validator_limits_ix(
                program_id,
                UpdateValidatorLimitsArgs { limits },
                UpdateValidatorLimitsAccounts {
                    manager,
                    vote: a.vote,
                    global,
                    validator,
                },
            );
            sign_and_send_transaction(rpc.clone(), ix, &kp)?;
            display_validator_config(&get_validator_config(rpc, validator)?, validator);
        }
        ValidatorCmd::SetOperator(a) => {
            let (validator, _) = derive_validator_config_address(&program_id, &a.vote);
            let ix = set_operator_ix(
                program_id,
                SetOperatorArgs {
                    operator: a.operator,
                },
                SetOperatorAccounts {
                    manager,
                    vote: a.vote,
                    global,
                    validator,
                },
            );
            sign_and_send_transaction(rpc.clone(), ix, &kp)?;
            display_validator_config(&get_validator_config(rpc, validator)?, validator);
        }
        ValidatorCmd::MigrateToV3(a) => {
            let (validator, _) = derive_validator_config_address(&program_id, &a.vote);
            let ix = migrate_validator_to_v3_ix(
                program_id,
                UpdateValidatorAccounts {
                    manager,
                    vote: a.vote,
                    global,
                    validator,
                    system_program: system_program::ID,
                },
            );
            sign_and_send_transaction(rpc.clone(), ix, &kp)?;
            display_validator_config(&get_validator_config(rpc, validator)?, validator);
        }
        ValidatorCmd::MigrateToV4(a) => {
            let (validator, _) = derive_validator_config_address(&program_id, &a.vote);
            let ix = migrate_validator_to_v4_ix(
                program_id,
                UpdateValidatorAccounts {
                    manager,
                    vote: a.vote,
                    global,
                    validator,
                    system_program: system_program::ID,
                },
            );
            sign_and_send_transaction(rpc.clone(), ix, &kp)?;
            display_validator_config(&get_validator_config(rpc, validator)?, validator);
        }
        ValidatorCmd::MigrateToV5(a) => {
            let (validator, _) = derive_validator_config_address(&program_id, &a.vote);
            let ix = migrate_validator_to_v5_ix(
                program_id,
                UpdateValidatorAccounts {
                    manager,
                    vote: a.vote,
                    global,
                    validator,
                    system_program: system_program::ID,
                },
            );
            sign_and_send_transaction(rpc.clone(), ix, &kp)?;
            display_validator_config(&get_validator_config(rpc, validator)?, validator);
        }
        ValidatorCmd::Show(a) => {
            let (validator, _) = derive_validator_config_address(&program_id, &a.vote);
            let cfg = get_validator_config(rpc, validator)?;
            display_validator_config(&cfg, validator);
            maybe_dump_config(&cfg.config, a.config_file.as_deref())?;
        }
        ValidatorCmd::Close(a) => {
            let (validator, _) = derive_validator_config_address(&program_id, &a.vote);
            let ix = close_validator_ix(
                program_id,
                CloseValidatorAccounts {
                    manager,
                    vote: a.vote,
                    global,
                    validator,
                },
            );
            sign_and_send_transaction(rpc, ix, &kp)?;
            println!("Closed validator config {validator} (vote {})", a.vote);
        }
    }
    Ok(())
}

fn run_proposal(
    rpc: Arc<RpcClient>,
    kp: Arc<solana_sdk::signature::Keypair>,
    program_id: Pubkey,
    cmd: ProposalCmd,
) -> Result<(), Box<dyn std::error::Error>> {
    let (global, _) = derive_global_config_address(&program_id);
    match cmd {
        ProposalCmd::Submit(a) => {
            let operator = kp.pubkey();
            let (validator, _) = derive_validator_config_address(&program_id, &a.vote);
            let (proposal, _) = derive_validator_proposal_address(&program_id, &a.vote);
            let config = load_config_from_file(&a.config_file)?;
            let payload = serialize_config(&config)?;
            if should_use_staging(&payload) {
                if !proposal_exists(rpc.as_ref(), &proposal) {
                    let ix = init_proposal_ix(
                        program_id,
                        InitProposalArgs {
                            config: Config::V5(ConfigV5::empty()),
                        },
                        InitProposalAccounts {
                            operator,
                            vote: a.vote,
                            validator,
                            proposal,
                            system_program: system_program::ID,
                        },
                    );
                    sign_and_send_transaction(rpc.clone(), ix, &kp)?;
                }
                publish_proposal_via_staging(
                    rpc.clone(),
                    &kp,
                    program_id,
                    operator,
                    a.vote,
                    validator,
                    proposal,
                    payload,
                )?;
            } else if proposal_exists(rpc.as_ref(), &proposal) {
                let ix = update_proposal_ix(
                    program_id,
                    UpdateProposalArgs { config },
                    UpdateProposalAccounts {
                        operator,
                        vote: a.vote,
                        validator,
                        proposal,
                        system_program: system_program::ID,
                    },
                );
                sign_and_send_transaction(rpc.clone(), ix, &kp)?;
            } else {
                let ix = init_proposal_ix(
                    program_id,
                    InitProposalArgs { config },
                    InitProposalAccounts {
                        operator,
                        vote: a.vote,
                        validator,
                        proposal,
                        system_program: system_program::ID,
                    },
                );
                sign_and_send_transaction(rpc.clone(), ix, &kp)?;
            }
            display_proposal(&get_proposal(rpc, proposal)?, proposal);
        }
        ProposalCmd::MigrateToV3(a) => {
            let operator = kp.pubkey();
            let (validator, _) = derive_validator_config_address(&program_id, &a.vote);
            let (proposal, _) = derive_validator_proposal_address(&program_id, &a.vote);
            let ix = migrate_proposal_to_v3_ix(
                program_id,
                UpdateProposalAccounts {
                    operator,
                    vote: a.vote,
                    validator,
                    proposal,
                    system_program: system_program::ID,
                },
            );
            sign_and_send_transaction(rpc.clone(), ix, &kp)?;
            display_proposal(&get_proposal(rpc, proposal)?, proposal);
        }
        ProposalCmd::MigrateToV4(a) => {
            let operator = kp.pubkey();
            let (validator, _) = derive_validator_config_address(&program_id, &a.vote);
            let (proposal, _) = derive_validator_proposal_address(&program_id, &a.vote);
            let ix = migrate_proposal_to_v4_ix(
                program_id,
                UpdateProposalAccounts {
                    operator,
                    vote: a.vote,
                    validator,
                    proposal,
                    system_program: system_program::ID,
                },
            );
            sign_and_send_transaction(rpc.clone(), ix, &kp)?;
            display_proposal(&get_proposal(rpc, proposal)?, proposal);
        }
        ProposalCmd::MigrateToV5(a) => {
            let operator = kp.pubkey();
            let (validator, _) = derive_validator_config_address(&program_id, &a.vote);
            let (proposal, _) = derive_validator_proposal_address(&program_id, &a.vote);
            let ix = migrate_proposal_to_v5_ix(
                program_id,
                UpdateProposalAccounts {
                    operator,
                    vote: a.vote,
                    validator,
                    proposal,
                    system_program: system_program::ID,
                },
            );
            sign_and_send_transaction(rpc.clone(), ix, &kp)?;
            display_proposal(&get_proposal(rpc, proposal)?, proposal);
        }
        ProposalCmd::Show(a) => {
            let (proposal, _) = derive_validator_proposal_address(&program_id, &a.vote);
            let cfg = get_proposal(rpc, proposal)?;
            display_proposal(&cfg, proposal);
            maybe_dump_config(&cfg.config, a.config_file.as_deref())?;
        }
        ProposalCmd::Approve(a) => {
            let manager = kp.pubkey();
            let (validator, _) = derive_validator_config_address(&program_id, &a.vote);
            let (proposal, _) = derive_validator_proposal_address(&program_id, &a.vote);
            let pending = get_proposal(rpc.clone(), proposal)?;
            let ix = approve_proposal_ix(
                program_id,
                ApproveProposalAccounts {
                    manager,
                    vote: a.vote,
                    operator: pending.operator,
                    global,
                    validator,
                    proposal,
                    system_program: system_program::ID,
                },
            );
            sign_and_send_transaction(rpc.clone(), ix, &kp)?;
            display_validator_config(&get_validator_config(rpc, validator)?, validator);
            println!("Approved proposal; proposal account closed");
        }
        ProposalCmd::Reject(a) => {
            let manager = kp.pubkey();
            let (validator, _) = derive_validator_config_address(&program_id, &a.vote);
            let (proposal, _) = derive_validator_proposal_address(&program_id, &a.vote);
            let pending = get_proposal(rpc.clone(), proposal)?;
            let ix = reject_proposal_ix(
                program_id,
                RejectProposalAccounts {
                    manager,
                    vote: a.vote,
                    operator: pending.operator,
                    global,
                    validator,
                    proposal,
                },
            );
            sign_and_send_transaction(rpc, ix, &kp)?;
            println!("Rejected proposal {proposal}; live validator config unchanged");
        }
    }
    Ok(())
}

fn run_union(
    rpc: Arc<RpcClient>,
    program_id: Pubkey,
    a: UnionArgs,
) -> Result<(), Box<dyn std::error::Error>> {
    let (global, _) = derive_global_config_address(&program_id);
    let g = get_global_config(rpc.clone(), global)?;
    let validator_cfg = a.vote.and_then(|vote| {
        let (validator, _) = derive_validator_config_address(&program_id, &vote);
        try_get_validator_config(rpc.clone(), validator).map(|c| c.config)
    });
    display_effective(&g.config, validator_cfg.as_ref())?;
    let effective = rakurai_client_config::sdk::effective_config(&g.config, validator_cfg.as_ref());
    maybe_dump_config(effective, a.config_file.as_deref())?;
    Ok(())
}
