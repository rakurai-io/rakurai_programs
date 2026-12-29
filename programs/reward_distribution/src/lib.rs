#![allow(unexpected_cfgs)]
use anchor_lang::prelude::*;
#[cfg(not(feature = "no-entrypoint"))]
use solana_security_txt::security_txt;

use crate::ErrorCode::{InvalidClientCommissionAccount, RakuraiSchedulerNotEnabled, Unauthorized};
use rakurai_activation::state::RakuraiActivationAccount;

#[cfg(not(feature = "no-entrypoint"))]
security_txt! {
    // Required fields
    name: "Rakurai Block Reward Distribution Program",
    project_url: "https://rakurai.io/",
    contacts: "link:https://rakurai.io/company,link:https://discord.gg/QzqQVBAMpp,link:https://t.me/rakurai_official,link:https://github.com/rakurai-io/rakurai-validator,link:https://docs.rakurai.io",
    policy: "https://rakurai.io/faqs",
    // Optional fields
    preferred_languages: "en",
    source_code: "https://github.com/rakurai-io/rakurai_programs"
}
pub mod merkle_proof;
pub mod sdk;
pub mod state;

pub use state::{
    validate_commission, ClaimStatus, DeficitUpdate, EpochAmountEntry, EpochAmountEntryV1,
    MerkleRoot, MevShareCollectionAccount, MevShareCollectionAccountV1, P2CConfigAccount,
    P2CEpochEntry, P2CSubscriptionAccount, P2CSubscriptionLedger, P2CSubscriptionStatus,
    RevenueKind, RevenueLedger, RevenueLedgerV1, RevenueShareAccount, RevenueShareAccountV1,
    RewardCollectionAccount, RewardDistributionConfigAccount, TipsAndMevShareConfigAccount,
    TipsCollectionAccount, TipsCollectionAccountV1, RAKURAI_REVENUE_NAME,
};

declare_id!("RAkd1EJg45QQHeuXy7JEWBhdNvsd64Z5PbZJWQT96iB");

#[program]
pub mod reward_distribution {
    use solana_program::program::invoke;
    use solana_system_interface::instruction as system_instruction;

    use super::*;
    use crate::ErrorCode::*;

    /// Sets up the singleton [RewardDistributionConfigAccount] to store global configuration settings for Rakurai.
    pub fn initialize(
        ctx: Context<Initialize>,
        authority: Pubkey,
        num_epochs_valid: u64,
        max_commission_bps: u16,
        client_commission_on_mev_commission_enabled: bool,
        revenue_manager_authority: Pubkey,
        bump: u8,
    ) -> Result<()> {
        let cfg = &mut ctx.accounts.config;
        cfg.authority = authority;
        cfg.num_epochs_valid = num_epochs_valid;
        cfg.max_commission_bps = max_commission_bps;
        cfg.set_mev_commission_enabled(client_commission_on_mev_commission_enabled);
        cfg.revenue_manager_authority = Some(revenue_manager_authority); // slot reserved in SIZE; set later via update_config
        cfg.bump = bump;
        cfg.validate()?;

        Ok(())
    }

    /// Deprecated: use [`initialize_reward_collection_account_v1`].
    #[allow(unused_variables)]
    pub fn initialize_reward_collection_account(
        ctx: Context<InitializeRewardCollectionAccount>,
        merkle_root_upload_authority: Pubkey,
        block_reward_commission_bps: u16,
        client_commission_account: Pubkey,
        client_commission_bps: u16,
        bump: u8,
    ) -> Result<()> {
        msg!("initialize_reward_collection_account is deprecated; use initialize_reward_collection_account_v1");
        err!(ErrorCode::Deprecated)
    }

    /// Initialize a new [RewardCollectionAccount] with Rakurai activation checks.
    pub fn initialize_reward_collection_account_v1(
        ctx: Context<InitializeRewardCollectionAccountV1>,
        merkle_root_upload_authority: Pubkey,
        block_reward_commission_bps: u16,
        client_commission_account: Pubkey,
        client_commission_bps: u16,
        bump: u8,
    ) -> Result<()> {
        initialize_reward_collection_account_inner(
            &ctx.accounts.config,
            ctx.accounts.reward_collection_account.key(),
            &mut ctx.accounts.reward_collection_account,
            &ctx.accounts.validator_vote_account,
            ctx.accounts.signer.key,
            merkle_root_upload_authority,
            block_reward_commission_bps,
            client_commission_account,
            client_commission_bps,
            bump,
        )
    }

    /// Update config fields. Only the [RewardDistributionConfigAccount] authority can invoke this.
    /// Grows legacy config accounts to the current [`RewardDistributionConfigAccount::SIZE`]
    /// (e.g. to persist `revenue_manager_authority`) before applying updates.
    pub fn update_config(
        ctx: Context<UpdateConfig>,
        new_config: RewardDistributionConfigAccount,
    ) -> Result<()> {
        UpdateConfig::auth(&ctx)?;

        let config = &mut ctx.accounts.config;
        config.authority = new_config.authority;
        config.num_epochs_valid = new_config.num_epochs_valid;
        config.max_commission_bps = new_config.max_commission_bps;
        config.set_mev_commission_enabled(new_config.is_mev_commission_enabled());
        config.revenue_manager_authority = new_config.revenue_manager_authority;
        config.validate()?;

        emit!(ConfigUpdatedEvent {
            authority: ctx.accounts.authority.key(),
        });

        Ok(())
    }

    /// Closes the reward distribution config account and reclaims rent.
    /// Only the config authority can invoke this instruction.
    pub fn close_config(ctx: Context<CloseConfig>) -> Result<()> {
        // Verify caller authority
        CloseConfig::auth(&ctx)?;

        let config_account = &mut ctx.accounts.config;
        let authority = &mut ctx.accounts.signer;

        // Transfer all lamports from config to authority
        let lamports_to_reclaim = config_account.to_account_info().lamports();
        **config_account.to_account_info().try_borrow_mut_lamports()? = 0;
        **authority.try_borrow_mut_lamports()? = authority
            .lamports()
            .checked_add(lamports_to_reclaim)
            .ok_or(ArithmeticError)?;

        // Emit closure event
        emit!(ConfigClosedEvent {
            authority: authority.key(),
            lamports_reclaimed: lamports_to_reclaim,
        });

        Ok(())
    }

    /// One-time init of the tips-and-mev-share config singleton (defaults for `initialize_revenue_share_account_v1`).
    pub fn initialize_tips_and_mev_share_config(
        ctx: Context<InitializeTipsAndMevShareConfig>,
        authority: Pubkey,
        tip_manager_authority: Pubkey,
        tip_commission_account: Pubkey,
        tip_commission_bps: u16,
        tip_epoch: u8,
        mev_share_manager_authority: Pubkey,
        mev_share_commission_account: Pubkey,
        mev_share_commission_bps: u16,
        mev_share_epoch: u8,
        bump: u8,
    ) -> Result<()> {
        let cfg = &mut ctx.accounts.tips_and_mev_share_config;
        cfg.authority = authority;
        cfg.bump = bump;
        cfg.tip_manager_authority = tip_manager_authority;
        cfg.tip_commission_account = tip_commission_account;
        cfg.tip_commission_bps = tip_commission_bps;
        cfg.tip_epoch = tip_epoch;
        cfg.mev_share_manager_authority = mev_share_manager_authority;
        cfg.mev_share_commission_account = mev_share_commission_account;
        cfg.mev_share_commission_bps = mev_share_commission_bps;
        cfg.mev_share_epoch = mev_share_epoch;
        cfg.validate()?;

        Ok(())
    }

    /// Updates tips-and-mev-share config defaults. Only the config authority can invoke this.
    pub fn update_tips_and_mev_share_config(
        ctx: Context<UpdateTipsAndMevShareConfig>,
        tip_manager_authority: Pubkey,
        tip_commission_account: Pubkey,
        tip_commission_bps: u16,
        tip_epoch: u8,
        mev_share_manager_authority: Pubkey,
        mev_share_commission_account: Pubkey,
        mev_share_commission_bps: u16,
        mev_share_epoch: u8,
    ) -> Result<()> {
        UpdateTipsAndMevShareConfig::auth(&ctx)?;

        let cfg = &mut ctx.accounts.tips_and_mev_share_config;
        cfg.tip_manager_authority = tip_manager_authority;
        cfg.tip_commission_account = tip_commission_account;
        cfg.tip_commission_bps = tip_commission_bps;
        cfg.tip_epoch = tip_epoch;
        cfg.mev_share_manager_authority = mev_share_manager_authority;
        cfg.mev_share_commission_account = mev_share_commission_account;
        cfg.mev_share_commission_bps = mev_share_commission_bps;
        cfg.mev_share_epoch = mev_share_epoch;
        cfg.validate()?;

        emit!(TipsAndMevShareConfigUpdatedEvent {
            authority: ctx.accounts.authority.key(),
        });

        Ok(())
    }

    /// Closes the tips-and-mev-share config account and reclaims rent.
    pub fn close_tips_and_mev_share_config(ctx: Context<CloseTipsAndMevShareConfig>) -> Result<()> {
        CloseTipsAndMevShareConfig::auth(&ctx)?;

        let config_account = &mut ctx.accounts.tips_and_mev_share_config;
        let authority = &mut ctx.accounts.signer;

        let lamports_to_reclaim = config_account.to_account_info().lamports();
        **config_account.to_account_info().try_borrow_mut_lamports()? = 0;
        **authority.try_borrow_mut_lamports()? = authority
            .lamports()
            .checked_add(lamports_to_reclaim)
            .ok_or(ArithmeticError)?;

        emit!(TipsAndMevShareConfigClosedEvent {
            authority: authority.key(),
            lamports_reclaimed: lamports_to_reclaim,
        });

        Ok(())
    }

    /// One-time init of the P2C config singleton (defaults for `initialize_p2c_subscription_account`).
    pub fn initialize_p2c_config(
        ctx: Context<InitializeP2CConfig>,
        authority: Pubkey,
        manager_authority: Pubkey,
        record_authority: Pubkey,
        max_epoch_entries: u8,
        commission_bps: u16,
        commission_account: Pubkey,
        grace_epochs: u8,
        bump: u8,
    ) -> Result<()> {
        let cfg = &mut ctx.accounts.p2c_config;
        cfg.authority = authority;
        cfg.bump = bump;
        cfg.manager_authority = manager_authority;
        cfg.record_authority = record_authority;
        cfg.max_epoch_entries = max_epoch_entries;
        cfg.commission_bps = commission_bps;
        cfg.commission_account = commission_account;
        cfg.grace_epochs = grace_epochs;
        cfg.validate()?;

        Ok(())
    }

    /// Updates P2C config defaults. Only the config authority can invoke this.
    pub fn update_p2c_config(
        ctx: Context<UpdateP2CConfig>,
        manager_authority: Pubkey,
        record_authority: Pubkey,
        max_epoch_entries: u8,
        commission_bps: u16,
        commission_account: Pubkey,
        grace_epochs: u8,
    ) -> Result<()> {
        UpdateP2CConfig::auth(&ctx)?;

        let cfg = &mut ctx.accounts.p2c_config;
        cfg.manager_authority = manager_authority;
        cfg.record_authority = record_authority;
        cfg.max_epoch_entries = max_epoch_entries;
        cfg.commission_bps = commission_bps;
        cfg.commission_account = commission_account;
        cfg.grace_epochs = grace_epochs;
        cfg.validate()?;

        emit!(P2CConfigUpdatedEvent {
            authority: ctx.accounts.authority.key(),
        });

        Ok(())
    }

    /// Closes the P2C config account and reclaims rent.
    pub fn close_p2c_config(ctx: Context<CloseP2CConfig>) -> Result<()> {
        CloseP2CConfig::auth(&ctx)?;

        let config_account = &mut ctx.accounts.p2c_config;
        let authority = &mut ctx.accounts.signer;

        let lamports_to_reclaim = config_account.to_account_info().lamports();
        **config_account.to_account_info().try_borrow_mut_lamports()? = 0;
        **authority.try_borrow_mut_lamports()? = authority
            .lamports()
            .checked_add(lamports_to_reclaim)
            .ok_or(ArithmeticError)?;

        emit!(P2CConfigClosedEvent {
            authority: authority.key(),
            lamports_reclaimed: lamports_to_reclaim,
        });

        Ok(())
    }

    /// Uploads a merkle root to the [RewardCollectionAccount]. Only the `merkle_root_upload_authority` can invoke this instruction.
    pub fn upload_merkle_root(
        ctx: Context<UploadMerkleRoot>,
        root: [u8; 32],
        max_total_claim: u64,
        max_num_nodes: u64,
    ) -> Result<()> {
        UploadMerkleRoot::auth(&ctx)?;

        let current_epoch = Clock::get()?.epoch;
        let reward_collection_acc = &mut ctx.accounts.reward_collection_account;

        if let Some(merkle_root) = &reward_collection_acc.merkle_root {
            if merkle_root.num_nodes_claimed > 0 {
                return Err(Unauthorized.into());
            }
        }
        if current_epoch <= reward_collection_acc.creation_epoch {
            return Err(PrematureMerkleRootUpload.into());
        }

        if current_epoch > reward_collection_acc.expires_at {
            return Err(ExpiredRewardCollectionAccount.into());
        }

        let account_info = reward_collection_acc.to_account_info();
        let min_rent = Rent::get()?.minimum_balance(account_info.data_len());
        let spendable =
            RewardCollectionAccount::spendable_lamports(account_info.lamports(), min_rent)?;
        if max_total_claim > spendable {
            return Err(ExceedsMaxClaim.into());
        }

        reward_collection_acc.merkle_root = Some(MerkleRoot {
            root,
            max_total_claim,
            max_num_nodes,
            total_funds_claimed: 0,
            num_nodes_claimed: 0,
        });
        reward_collection_acc.validate()?;

        emit!(MerkleRootUploadedEvent {
            merkle_root_upload_authority: ctx.accounts.merkle_root_upload_authority.key(),
            reward_collection_account: reward_collection_acc.key(),
        });

        Ok(())
    }

    /// Transfers staker rewards to the [RewardCollectionAccount] and client commission to commission account from `total_rewards`.
    /// Invoked every leader turn.
    pub fn transfer_staker_rewards(
        ctx: Context<TransferStakerRewards>,
        total_rewards: u64,
    ) -> Result<()> {
        TransferStakerRewards::auth(&ctx)?;

        if total_rewards == 0 {
            return Err(RewardsTooLow.into());
        }

        let reward_collection_acc = &ctx.accounts.reward_collection_account;

        // Calculate client commission (basis points)
        let client_commission_amount = total_rewards
            .checked_mul(reward_collection_acc.client_commission_bps as u64)
            .ok_or(ArithmeticError)?
            .checked_div(10_000)
            .ok_or(ArithmeticError)?;

        let staker_rewards = total_rewards
            .checked_sub(client_commission_amount)
            .ok_or(ArithmeticError)?;

        // Transfer client commission if applicable
        if client_commission_amount > 0 {
            invoke(
                &system_instruction::transfer(
                    &ctx.accounts.signer.key(),
                    &ctx.accounts.client_commission_account.key(),
                    client_commission_amount,
                ),
                &[
                    ctx.accounts.signer.to_account_info(),
                    ctx.accounts.client_commission_account.to_account_info(),
                    ctx.accounts.system_program.to_account_info(),
                ],
            )?;
        }

        // Transfer remaining rewards to [RewardCollectionAccount]
        if staker_rewards > 0 {
            invoke(
                &system_instruction::transfer(
                    &ctx.accounts.signer.key(),
                    &reward_collection_acc.key(),
                    staker_rewards,
                ),
                &[
                    ctx.accounts.signer.to_account_info(),
                    reward_collection_acc.to_account_info(),
                    ctx.accounts.system_program.to_account_info(),
                ],
            )?;
        }

        emit!(StakerRewardsTransferredEvent {
            staker_rewards,
            client_commission_amount,
            total_rewards,
        });

        Ok(())
    }

    /// Deducts client commission from MEV rewards earned by the validator.
    pub fn transfer_client_commission_on_mev_commission(
        ctx: Context<TransferClientCommissionOnMevCommission>,
        mev_rewards: u64,
    ) -> Result<()> {
        TransferClientCommissionOnMevCommission::auth(&ctx)?;

        if mev_rewards == 0 {
            return Err(RewardsTooLow.into());
        }

        let reward_collection_acc = &mut ctx.accounts.reward_collection_account;

        // Prevent double deduction
        if let Some(amount) = reward_collection_acc.client_mev_commission_deducted {
            if amount > 0 {
                return Err(MevCommissionAlreadyDeducted.into());
            }
        }

        // Calculate client commission
        let client_mev_commission = mev_rewards
            .checked_mul(reward_collection_acc.client_commission_bps as u64)
            .ok_or(ArithmeticError)?
            .checked_div(10_000)
            .ok_or(ArithmeticError)?;

        // Transfer commission if > 0
        if client_mev_commission > 0 {
            invoke(
                &system_instruction::transfer(
                    &ctx.accounts.signer.key(),
                    &ctx.accounts.client_commission_account.key(),
                    client_mev_commission,
                ),
                &[
                    ctx.accounts.signer.to_account_info(),
                    ctx.accounts.client_commission_account.to_account_info(),
                    ctx.accounts.system_program.to_account_info(),
                ],
            )?;

            reward_collection_acc.client_mev_commission_deducted = Some(client_mev_commission);
        }

        // Emit event
        emit!(MevCommissionTransferredEvent {
            mev_rewards,
            commission_amount: client_mev_commission,
        });

        Ok(())
    }

    /// Permissionless; can only be invoked once the [`RewardCollectionAccount`] has expired.
    pub fn close_claim_status(ctx: Context<CloseClaimStatus>) -> Result<()> {
        let claim_status = &ctx.accounts.claim_status;

        if Clock::get()?.epoch <= claim_status.expires_at {
            return Err(PrematureCloseClaimStatus.into());
        }

        emit!(ClaimStatusClosedEvent {
            claim_status_payer: ctx.accounts.claim_status_payer.key(),
            claim_status_account: claim_status.key(),
        });

        Ok(())
    }

    /// Sends unclaimed funds to the `initializer` and closes the [`RewardCollectionAccount`],
    /// returning rent to the validator.
    pub fn close_reward_collection_account(
        ctx: Context<CloseRewardCollectionAccount>,
        _epoch: u64,
    ) -> Result<()> {
        CloseRewardCollectionAccount::auth(&ctx)?;

        let reward_collection_account = &mut ctx.accounts.reward_collection_account;

        if Clock::get()?.epoch <= reward_collection_account.expires_at {
            return Err(PrematureCloseRewardCollectionAccount.into());
        }

        let expired_amount = RewardCollectionAccount::claim_expired(
            reward_collection_account.to_account_info(),
            ctx.accounts.initializer.to_account_info(),
        )?;
        reward_collection_account.validate()?;

        emit!(RewardCollectionAccountClosedEvent {
            initializer: ctx.accounts.initializer.key(),
            reward_collection_account: reward_collection_account.key(),
            expired_amount,
        });

        Ok(())
    }

    /// Claims rewards for a staker from the [RewardCollectionAccount] according to their merkle proof.
    pub fn claim(ctx: Context<Claim>, bump: u8, amount: u64, proof: Vec<[u8; 32]>) -> Result<()> {
        let claim_status = &mut ctx.accounts.claim_status;
        claim_status.bump = bump;

        let claimant_account = &mut ctx.accounts.claimant;
        let reward_collection_account = &mut ctx.accounts.reward_collection_account;

        let clock = Clock::get()?;
        if clock.epoch > reward_collection_account.expires_at {
            return Err(ExpiredRewardCollectionAccount.into());
        }

        if claim_status.is_claimed {
            return Err(FundsAlreadyClaimed.into());
        }

        let reward_distribution_info = reward_collection_account.to_account_info();
        let reward_distribution_epoch_expires_at = reward_collection_account.expires_at;
        let merkle_root = reward_collection_account
            .merkle_root
            .as_mut()
            .ok_or(RootNotUploaded)?;

        let node = &solana_program::hash::hashv(&[
            &[0u8],
            &solana_program::hash::hashv(&[
                &claimant_account.key().to_bytes(),
                &amount.to_le_bytes(),
            ])
            .to_bytes(),
        ]);

        if !merkle_proof::verify(proof, merkle_root.root, node.to_bytes()) {
            return Err(InvalidProof.into());
        }

        RewardCollectionAccount::claim(
            reward_distribution_info,
            claimant_account.to_account_info(),
            amount,
        )?;

        claim_status.amount = amount;
        claim_status.is_claimed = true;
        claim_status.slot_claimed_at = clock.slot;
        claim_status.claimant = claimant_account.key();
        claim_status.claim_status_payer = ctx.accounts.payer.key();
        claim_status.expires_at = reward_distribution_epoch_expires_at;

        merkle_root.total_funds_claimed = merkle_root
            .total_funds_claimed
            .checked_add(amount)
            .ok_or(ArithmeticError)?;
        if merkle_root.total_funds_claimed > merkle_root.max_total_claim {
            return Err(ExceedsMaxClaim.into());
        }

        merkle_root.num_nodes_claimed = merkle_root
            .num_nodes_claimed
            .checked_add(1)
            .ok_or(ArithmeticError)?;
        if merkle_root.num_nodes_claimed > merkle_root.max_num_nodes {
            return Err(ExceedsMaxNumNodes.into());
        }

        emit!(ClaimedEvent {
            reward_collection_account: reward_collection_account.key(),
            payer: ctx.accounts.payer.key(),
            claimant: claimant_account.key(),
            amount
        });

        reward_collection_account.validate()?;

        Ok(())
    }

    /// Deprecated: use [`initialize_revenue_share_account_v1`].
    #[allow(unused_variables)]
    pub fn initialize_revenue_share_account(
        ctx: Context<InitializeRevenueShareAccount>,
        share_kind: RevenueKind,
        name: [u8; 32],
        record_authority: Pubkey,
        max_epoch_entries: u8,
        commission_bps: u16,
        commission_account: Pubkey,
        bump: u8,
    ) -> Result<()> {
        msg!("initialize_revenue_share_account is deprecated; use initialize_revenue_share_account_v1");
        err!(ErrorCode::Deprecated)
    }

    /// Initializes a revenue share vault using [`TipsAndMevShareConfigAccount`] defaults (no RD config).
    /// Manager/commission/epoch come from config; `record_authority` is an instruction arg (like legacy).
    pub fn initialize_revenue_share_account_v1(
        ctx: Context<InitializeRevenueShareAccountV1>,
        share_kind: RevenueKind,
        name: [u8; 32],
        record_authority: Pubkey,
        bump: u8,
    ) -> Result<()> {
        let (manager_authority, commission_account, commission_bps, max_epoch_entries) = ctx
            .accounts
            .tips_and_mev_share_config
            .defaults_for(share_kind);

        InitializeRevenueShareAccountV1::auth(
            &ctx,
            name,
            record_authority,
            max_epoch_entries,
            commission_bps,
            commission_account,
        )?;

        let revenue_share_account = &mut ctx.accounts.revenue_share_account;
        revenue_share_account.populate_on_init(
            share_kind,
            name,
            ctx.accounts.validator_vote_account.key(),
            ctx.accounts.payer.key(),
            manager_authority,
            record_authority,
            max_epoch_entries,
            commission_bps,
            commission_account,
            bump,
        )?;

        emit!(RevenueShareAccountInitializedEvent {
            revenue_share_account: revenue_share_account.key(),
            share_kind,
            name,
            validator_vote: revenue_share_account.validator_vote,
            initializer: ctx.accounts.payer.key(),
            manager_authority,
            record_authority,
            max_epoch_entries,
            commission_bps,
            commission_account,
        });

        Ok(())
    }

    /// Records revenue for the current epoch on a **legacy** TCA/MCA (`REVENUE_SHARE`).
    pub fn record_revenue(ctx: Context<RecordRevenue>, amount: u64) -> Result<()> {
        RecordRevenue::auth(&ctx)?;

        let epoch = Clock::get()?.epoch;
        let revenue_share_account = &mut ctx.accounts.revenue_share_account;
        revenue_share_account.record_revenue(epoch, amount)?;

        emit!(RevenueRecordedEvent {
            revenue_share_account: revenue_share_account.key(),
            share_kind: revenue_share_account.share_kind,
            epoch,
            amount,
        });

        Ok(())
    }

    /// Records revenue on a **TCAV1** vault (`REVENUE_SHARE_V1`) for the current cluster epoch.
    /// Rakurai tip TCAV1 also credits `transferred_amount`.
    /// If the ledger is full of unclaimed rows, the oldest epoch is moved into `deficit`.
    pub fn record_revenue_v1(ctx: Context<RecordRevenueV1>, amount: u64) -> Result<()> {
        RecordRevenueV1::auth(&ctx)?;
        record_revenue_v1_impl(ctx, Clock::get()?.epoch, amount)
    }

    /// Like [`record_revenue_v1`], but attributes to an explicit `epoch` (must not be in the future).
    pub fn record_revenue_v1_with_epoch(
        ctx: Context<RecordRevenueV1>,
        epoch: u64,
        amount: u64,
    ) -> Result<()> {
        RecordRevenueV1::auth(&ctx)?;
        require_epoch_not_future(epoch)?;
        record_revenue_v1_impl(ctx, epoch, amount)
    }

    /// Record attributed amount and settle SOL in one ix on TCAV1 / MCAV1 (non-Rakurai tip).
    /// `epoch` must not be in the future. Auth: `record_authority`. Payer funds the transfer.
    pub fn record_and_transfer(
        ctx: Context<RecordAndTransfer>,
        epoch: u64,
        amount: u64,
    ) -> Result<()> {
        RecordAndTransfer::auth(&ctx)?;
        require_epoch_not_future(epoch)?;

        if ctx.accounts.revenue_share_account.is_rakurai_tip_tca() {
            // Rakurai tip auto-credits transferred on record; transfer would double-count.
            return Err(Unauthorized.into());
        }
        if amount == 0 {
            return Err(RewardsTooLow.into());
        }

        let revenue_key = ctx.accounts.revenue_share_account.key();
        let share_kind = ctx.accounts.revenue_share_account.share_kind;

        {
            let revenue_share_account = &mut ctx.accounts.revenue_share_account;
            let eviction = revenue_share_account.record_revenue(epoch, amount)?;
            if let Some(evicted) = eviction {
                emit!(RevenueLedgerEvictedToDeficitEvent {
                    revenue_share_account: revenue_key,
                    share_kind,
                    evicted_epoch: evicted.epoch,
                    unpaid: evicted.unpaid,
                    amount: evicted.amount,
                    settled: evicted.settled,
                    deficit: revenue_share_account.deficit,
                    new_epoch: epoch,
                });
            }
            // Ensure entry is unclaimed before CPI (new epoch is always unclaimed).
            let entry = revenue_share_account.ledger.get_mut(epoch)?;
            if entry.claimed {
                return Err(EpochAlreadyClaimed.into());
            }
        }

        invoke(
            &system_instruction::transfer(ctx.accounts.payer.key, &revenue_key, amount),
            &[
                ctx.accounts.payer.to_account_info(),
                ctx.accounts.revenue_share_account.to_account_info(),
                ctx.accounts.system_program.to_account_info(),
            ],
        )?;

        let revenue_share_account = &mut ctx.accounts.revenue_share_account;
        revenue_share_account.credit_transferred(epoch, amount)?;

        let transferred_amount = revenue_share_account
            .ledger
            .entries
            .iter()
            .find(|e| e.epoch == epoch)
            .map(|e| e.transferred_amount)
            .unwrap_or(0);

        emit!(RevenueRecordedEvent {
            revenue_share_account: revenue_key,
            share_kind,
            epoch,
            amount,
        });
        emit!(RevenueSettledEvent {
            revenue_share_account: revenue_key,
            share_kind,
            epoch,
            amount,
            payer: ctx.accounts.payer.key(),
            transferred_amount,
        });

        Ok(())
    }

    /// For non-Rakurai TCAV1 vaults: CPI system-transfer SOL into the vault, then `credit_transferred`.
    pub fn settle_revenue(ctx: Context<SettleRevenue>, epoch: u64, amount: u64) -> Result<()> {
        if ctx.accounts.revenue_share_account.is_rakurai_tip_tca() {
            return Err(Unauthorized.into());
        }

        {
            let entry = ctx.accounts.revenue_share_account.ledger.get_mut(epoch)?;
            if entry.claimed {
                return Err(EpochAlreadyClaimed.into());
            }
            if amount == 0 {
                return Err(RewardsTooLow.into());
            }
            let _ = entry
                .transferred_amount
                .checked_add(amount)
                .ok_or(ArithmeticError)?;
        }

        invoke(
            &system_instruction::transfer(
                ctx.accounts.payer.key,
                &ctx.accounts.revenue_share_account.key(),
                amount,
            ),
            &[
                ctx.accounts.payer.to_account_info(),
                ctx.accounts.revenue_share_account.to_account_info(),
                ctx.accounts.system_program.to_account_info(),
            ],
        )?;

        let revenue_share_account = &mut ctx.accounts.revenue_share_account;
        revenue_share_account.credit_transferred(epoch, amount)?;

        let transferred_amount = revenue_share_account
            .ledger
            .entries
            .iter()
            .find(|e| e.epoch == epoch)
            .map(|e| e.transferred_amount)
            .unwrap_or(0);

        emit!(RevenueSettledEvent {
            revenue_share_account: revenue_share_account.key(),
            share_kind: revenue_share_account.share_kind,
            epoch,
            amount,
            payer: ctx.accounts.payer.key(),
            transferred_amount,
        });

        Ok(())
    }

    /// Claims revenue on a **legacy** TCA/MCA (pays recorded `amount` if vault funded).
    /// Rakurai tip vaults skip commission (tip-manager drain already took that cut).
    pub fn claim_revenue(ctx: Context<ClaimRevenue>, epoch: u64) -> Result<()> {
        ClaimRevenue::auth(&ctx)?;

        let revenue_share_account = &mut ctx.accounts.revenue_share_account;
        let share_kind = revenue_share_account.share_kind;
        let commission_bps = if revenue_share_account.is_rakurai_tip_tca() {
            0
        } else {
            revenue_share_account.commission_bps
        };
        let revenue_share_key = revenue_share_account.key();
        let revenue_share_account_info = revenue_share_account.to_account_info();
        let acc: &mut RevenueShareAccount = &mut *revenue_share_account;
        let (commission_amount, validator_amount) = RevenueShareAccount::claim_revenue(
            &mut acc.ledger,
            revenue_share_account_info,
            ctx.accounts.commission_account.to_account_info(),
            ctx.accounts.validator_identity.to_account_info(),
            commission_bps,
            epoch,
        )?;

        emit!(RevenueClaimedEvent {
            revenue_share_account: revenue_share_key,
            share_kind,
            validator_identity: ctx.accounts.validator_identity.key(),
            commission_account: ctx.accounts.commission_account.key(),
            epoch,
            commission_amount,
            validator_amount,
            claimable: commission_amount.checked_add(validator_amount).unwrap_or(0),
            shortfall: 0,
            deficit: 0,
        });

        Ok(())
    }

    /// Claims revenue on a **TCAV1** vault (pays `transferred_amount`; underfund → `deficit`).
    /// Rakurai tip vaults skip commission (tip-manager drain already took that cut).
    pub fn claim_revenue_v1(ctx: Context<ClaimRevenueV1>, epoch: u64) -> Result<()> {
        ClaimRevenueV1::auth(&ctx)?;

        let revenue_share_account = &mut ctx.accounts.revenue_share_account;
        let share_kind = revenue_share_account.share_kind;
        let commission_bps = if revenue_share_account.is_rakurai_tip_tca() {
            0
        } else {
            revenue_share_account.commission_bps
        };
        let revenue_share_key = revenue_share_account.key();
        let revenue_share_account_info = revenue_share_account.to_account_info();
        let acc: &mut RevenueShareAccountV1 = &mut *revenue_share_account;
        let (commission_amount, validator_amount, claimable, shortfall) =
            RevenueShareAccountV1::claim_revenue(
                &mut acc.ledger,
                &mut acc.deficit,
                revenue_share_account_info,
                ctx.accounts.commission_account.to_account_info(),
                ctx.accounts.validator_identity.to_account_info(),
                commission_bps,
                epoch,
            )?;

        emit!(RevenueClaimedEvent {
            revenue_share_account: revenue_share_key,
            share_kind,
            validator_identity: ctx.accounts.validator_identity.key(),
            commission_account: ctx.accounts.commission_account.key(),
            epoch,
            commission_amount,
            validator_amount,
            claimable,
            shortfall,
            deficit: acc.deficit,
        });

        Ok(())
    }

    /// Manager pays open TCAV1/MCAV1 `deficit` from SOL already on the vault (no funder deposit).
    /// Same commission split as `claim_revenue_v1` / `clear_deficit_v1`. Partial OK.
    pub fn claim_deficit_v1(ctx: Context<ClaimDeficitV1>, amount: u64) -> Result<()> {
        ClaimDeficitV1::auth(&ctx)?;

        if amount == 0 {
            return Err(RewardsTooLow.into());
        }
        if ctx.accounts.revenue_share_account.deficit == 0 {
            return Err(NoDeficit.into());
        }

        let applied = amount.min(ctx.accounts.revenue_share_account.deficit);
        let revenue_share_account = &mut ctx.accounts.revenue_share_account;
        let share_kind = revenue_share_account.share_kind;
        let commission_bps = if revenue_share_account.is_rakurai_tip_tca() {
            0
        } else {
            revenue_share_account.commission_bps
        };
        let key = revenue_share_account.key();
        let vault_info = revenue_share_account.to_account_info();
        let manager = ctx.accounts.manager_authority.key();
        let acc: &mut RevenueShareAccountV1 = &mut *revenue_share_account;

        let (paid, commission_amount, validator_amount) = RevenueShareAccountV1::clear_deficit(
            &mut acc.deficit,
            vault_info,
            ctx.accounts.commission_account.to_account_info(),
            ctx.accounts.validator_identity.to_account_info(),
            commission_bps,
            applied,
        )?;

        emit!(RevenueDeficitClearedEvent {
            revenue_share_account: key,
            share_kind,
            funder: manager,
            amount_paid: paid,
            commission_amount,
            validator_amount,
            deficit_remaining: acc.deficit,
        });

        Ok(())
    }

    /// Sets the cumulative `deficit` field on TCAV1. Manager authority only.
    pub fn update_deficit(ctx: Context<UpdateDeficit>, update: DeficitUpdate) -> Result<()> {
        UpdateDeficit::auth(&ctx)?;

        let revenue_share_account = &mut ctx.accounts.revenue_share_account;
        let previous = revenue_share_account.deficit;
        let deficit = update.apply(previous)?;
        revenue_share_account.deficit = deficit;

        emit!(RevenueDeficitUpdatedEvent {
            revenue_share_account: revenue_share_account.key(),
            share_kind: revenue_share_account.share_kind,
            previous_deficit: previous,
            deficit,
            update,
            authority: ctx.accounts.manager_authority.key(),
        });

        Ok(())
    }

    /// Funder deposits SOL; vault deducts up to open deficit and pays commission + validator.
    /// Same split as `claim_revenue_v1` (Rakurai tip forces 0 commission). Partial clear OK.
    pub fn clear_deficit_v1(ctx: Context<ClearDeficitV1>, amount: u64) -> Result<()> {
        if amount == 0 {
            return Err(RewardsTooLow.into());
        }
        if ctx.accounts.revenue_share_account.deficit == 0 {
            return Err(NoDeficit.into());
        }

        let applied = amount.min(ctx.accounts.revenue_share_account.deficit);

        invoke(
            &system_instruction::transfer(
                ctx.accounts.funder.key,
                &ctx.accounts.revenue_share_account.key(),
                applied,
            ),
            &[
                ctx.accounts.funder.to_account_info(),
                ctx.accounts.revenue_share_account.to_account_info(),
                ctx.accounts.system_program.to_account_info(),
            ],
        )?;

        let revenue_share_account = &mut ctx.accounts.revenue_share_account;
        let share_kind = revenue_share_account.share_kind;
        let commission_bps = if revenue_share_account.is_rakurai_tip_tca() {
            0
        } else {
            revenue_share_account.commission_bps
        };
        let key = revenue_share_account.key();
        let vault_info = revenue_share_account.to_account_info();
        let acc: &mut RevenueShareAccountV1 = &mut *revenue_share_account;

        let (paid, commission_amount, validator_amount) = RevenueShareAccountV1::clear_deficit(
            &mut acc.deficit,
            vault_info,
            ctx.accounts.commission_account.to_account_info(),
            ctx.accounts.validator_identity.to_account_info(),
            commission_bps,
            applied,
        )?;

        emit!(RevenueDeficitClearedEvent {
            revenue_share_account: key,
            share_kind,
            funder: ctx.accounts.funder.key(),
            amount_paid: paid,
            commission_amount,
            validator_amount,
            deficit_remaining: acc.deficit,
        });

        Ok(())
    }

    /// Updates revenue share config (`commission_bps`, `commission_account`, `block_reward_conversion_enabled`). Manager authority only.
    pub fn update_revenue_share_config(
        ctx: Context<UpdateRevenueShareConfig>,
        commission_bps: u16,
        commission_account: Pubkey,
        block_reward_conversion_enabled: bool,
        record_authority: Option<Pubkey>,
    ) -> Result<()> {
        UpdateRevenueShareConfig::auth(&ctx, commission_bps, commission_account)?;

        let revenue_share_account = &mut ctx.accounts.revenue_share_account;
        revenue_share_account.update_commission(
            commission_bps,
            commission_account,
            block_reward_conversion_enabled,
            ctx.accounts.manager_authority.key(),
            record_authority,
        )?;

        emit!(RevenueShareConfigUpdatedEvent {
            revenue_share_account: revenue_share_account.key(),
            share_kind: revenue_share_account.share_kind,
            commission_bps,
            commission_account,
            block_reward_conversion_enabled,
            record_authority: revenue_share_account.record_authority,
        });

        Ok(())
    }

    /// Marks a claimed epoch ledger entry as `block_reward_converted`.
    /// Requires entry claimed and entry flag still false.
    /// Callable by manager, record authority, or validator identity (vote node signer).
    pub fn update_epoch_converted_to_block_reward(
        ctx: Context<UpdateEpochConvertedToBlockReward>,
        epoch: u64,
    ) -> Result<()> {
        UpdateEpochConvertedToBlockReward::auth(&ctx)?;

        let revenue_share_account = &mut ctx.accounts.revenue_share_account;
        revenue_share_account.mark_epoch_converted_to_block_reward(epoch)?;

        emit!(RevenueEpochConvertedToBlockRewardUpdatedEvent {
            revenue_share_account: revenue_share_account.key(),
            share_kind: revenue_share_account.share_kind,
            epoch,
            authority: ctx.accounts.signer.key(),
        });

        Ok(())
    }

    /// Closes a **legacy** revenue share account (`REVENUE_SHARE`). Rent to initializer.
    pub fn close_revenue_share_account(ctx: Context<CloseRevenueShareAccount>) -> Result<()> {
        CloseRevenueShareAccount::auth(&ctx)?;
        Ok(())
    }

    /// Closes a **TCAV1** revenue share account (`REVENUE_SHARE_V1`). Rent to initializer.
    pub fn close_revenue_share_account_v1(ctx: Context<CloseRevenueShareAccountV1>) -> Result<()> {
        CloseRevenueShareAccountV1::auth(&ctx)?;
        Ok(())
    }

    /// Updates TCAV1 config. Manager authority only.
    pub fn update_revenue_share_config_v1(
        ctx: Context<UpdateRevenueShareConfigV1>,
        commission_bps: u16,
        commission_account: Pubkey,
        block_reward_conversion_enabled: bool,
        record_authority: Option<Pubkey>,
    ) -> Result<()> {
        UpdateRevenueShareConfigV1::auth(&ctx, commission_bps, commission_account)?;

        let revenue_share_account = &mut ctx.accounts.revenue_share_account;
        revenue_share_account.update_commission(
            commission_bps,
            commission_account,
            block_reward_conversion_enabled,
            ctx.accounts.manager_authority.key(),
            record_authority,
        )?;

        emit!(RevenueShareConfigUpdatedEvent {
            revenue_share_account: revenue_share_account.key(),
            share_kind: revenue_share_account.share_kind,
            commission_bps,
            commission_account,
            block_reward_conversion_enabled,
            record_authority: revenue_share_account.record_authority,
        });

        Ok(())
    }

    /// Hands a TCAV1 / MCAV1 vault to a new manager; ledger, deficit and lamports are untouched.
    /// Current and new manager must both sign, so a mistyped key cannot lock the vault.
    pub fn update_manager_authority_v1(ctx: Context<UpdateManagerAuthorityV1>) -> Result<()> {
        UpdateManagerAuthorityV1::auth(&ctx)?;

        let revenue_share_account = &mut ctx.accounts.revenue_share_account;
        let previous_manager_authority = revenue_share_account.manager_authority;
        revenue_share_account.manager_authority = ctx.accounts.new_manager_authority.key();
        revenue_share_account.validate()?;

        emit!(RevenueManagerAuthorityUpdatedEvent {
            revenue_share_account: revenue_share_account.key(),
            share_kind: revenue_share_account.share_kind,
            previous_manager_authority,
            manager_authority: revenue_share_account.manager_authority,
        });

        Ok(())
    }

    /// Marks a claimed TCAV1 epoch as `block_reward_converted`.
    pub fn update_epoch_converted_to_block_reward_v1(
        ctx: Context<UpdateEpochConvertedToBlockRewardV1>,
        epoch: u64,
    ) -> Result<()> {
        UpdateEpochConvertedToBlockRewardV1::auth(&ctx)?;

        let revenue_share_account = &mut ctx.accounts.revenue_share_account;
        revenue_share_account.mark_epoch_converted_to_block_reward(epoch)?;

        emit!(RevenueEpochConvertedToBlockRewardUpdatedEvent {
            revenue_share_account: revenue_share_account.key(),
            share_kind: revenue_share_account.share_kind,
            epoch,
            authority: ctx.accounts.signer.key(),
        });

        Ok(())
    }

    /// Credits `transferred_amount` on TCAV1 without moving lamports.
    pub fn update_transferred_amount(
        ctx: Context<UpdateTransferredAmount>,
        epoch: u64,
        amount: u64,
    ) -> Result<()> {
        UpdateTransferredAmount::auth(&ctx)?;

        let revenue_share_account = &mut ctx.accounts.revenue_share_account;
        revenue_share_account.credit_transferred(epoch, amount)?;

        let transferred_amount = revenue_share_account
            .ledger
            .entries
            .iter()
            .find(|e| e.epoch == epoch)
            .map(|e| e.transferred_amount)
            .unwrap_or(0);

        emit!(RevenueTransferredAmountUpdatedEvent {
            revenue_share_account: revenue_share_account.key(),
            share_kind: revenue_share_account.share_kind,
            epoch,
            amount,
            transferred_amount,
            authority: ctx.accounts.authority.key(),
        });

        Ok(())
    }

    // ---- P2C subscription escrow ----

    /// Manager-only create of a prepaid P2C subscription PDA (`P2C_SUBSCRIPTION` + name + vote).
    /// Initializes a P2C subscription escrow using [`P2CConfigAccount`] defaults.
    /// Any payer may create; manager / record / commission / grace / capacity come from config.
    pub fn initialize_p2c_subscription_account(
        ctx: Context<InitializeP2CSubscriptionAccount>,
        name: [u8; 32],
        bump: u8,
    ) -> Result<()> {
        InitializeP2CSubscriptionAccount::auth(&ctx, name)?;

        let (
            manager_authority,
            record_authority,
            max_epoch_entries,
            commission_bps,
            commission_account,
            grace_epochs,
        ) = ctx.accounts.p2c_config.defaults_for_psa();

        let p2c = &mut ctx.accounts.p2c_subscription_account;
        p2c.populate_on_init(
            name,
            ctx.accounts.validator_vote_account.key(),
            ctx.accounts.payer.key(),
            manager_authority,
            record_authority,
            max_epoch_entries,
            commission_bps,
            commission_account,
            grace_epochs,
            bump,
        )?;

        emit!(P2CSubscriptionInitializedEvent {
            p2c_subscription_account: p2c.key(),
            name,
            validator_vote: p2c.validator_vote,
            manager_authority,
            record_authority,
            max_epoch_entries,
            commission_bps,
            commission_account,
            grace_epochs: p2c.grace_epochs,
        });

        Ok(())
    }

    /// Top up prepaid SOL on the P2C escrow (any funder).
    pub fn fund_p2c_subscription(ctx: Context<FundP2CSubscription>, amount: u64) -> Result<()> {
        if amount == 0 {
            return Err(RewardsTooLow.into());
        }

        invoke(
            &system_instruction::transfer(
                ctx.accounts.funder.key,
                &ctx.accounts.p2c_subscription_account.key(),
                amount,
            ),
            &[
                ctx.accounts.funder.to_account_info(),
                ctx.accounts.p2c_subscription_account.to_account_info(),
                ctx.accounts.system_program.to_account_info(),
            ],
        )?;

        emit!(P2CSubscriptionFundedEvent {
            p2c_subscription_account: ctx.accounts.p2c_subscription_account.key(),
            funder: ctx.accounts.funder.key(),
            amount,
        });

        Ok(())
    }

    /// Record epoch fee once.
    /// `updates` is optional metadata — pass `0` when not supplied.
    /// If the ledger is full of unclaimed rows, the oldest epoch is moved into `deficit`.
    pub fn record_p2c_subscription(
        ctx: Context<RecordP2CSubscription>,
        epoch: u64,
        updates: u64,
        recorded_amount: u64,
    ) -> Result<()> {
        RecordP2CSubscription::auth(&ctx)?;

        let p2c_key = ctx.accounts.p2c_subscription_account.key();
        let p2c = &mut ctx.accounts.p2c_subscription_account;
        let eviction = p2c.record(epoch, updates, recorded_amount)?;

        if let Some(evicted) = eviction {
            emit!(P2CLedgerEvictedToDeficitEvent {
                p2c_subscription_account: p2c_key,
                evicted_epoch: evicted.epoch,
                unpaid: evicted.unpaid,
                amount: evicted.amount,
                settled: evicted.settled,
                deficit: p2c.deficit,
                new_epoch: epoch,
            });
        }

        emit!(P2CSubscriptionRecordedEvent {
            p2c_subscription_account: p2c_key,
            epoch,
            updates,
            recorded_amount,
        });

        Ok(())
    }

    /// Claim epoch fee from prepaid SOL.
    ///
    /// Pays `min(remaining due, free prepaid)` to commission + identity and notes it.
    /// Marks claimed when fully paid, or when `force_claim` closes with the rest as `deficit`.
    pub fn claim_epoch_p2c_subscription(
        ctx: Context<ClaimEpochP2CSubscription>,
        epoch: u64,
        force_claim: bool,
    ) -> Result<()> {
        ClaimEpochP2CSubscription::auth(&ctx)?;

        let p2c = &mut ctx.accounts.p2c_subscription_account;
        let p2c_key = p2c.key();
        let commission_bps = p2c.commission_bps;
        let grace_epochs = p2c.grace_epochs;
        let p2c_info = p2c.to_account_info();
        let acc: &mut P2CSubscriptionAccount = &mut *p2c;

        let (commission_amount, validator_amount, paid, amount_deducted, shortfall, closed) =
            P2CSubscriptionAccount::claim_epoch(
                &mut acc.ledger,
                &mut acc.deficit,
                &mut acc.unpaid_streak,
                &mut acc.status,
                grace_epochs,
                p2c_info,
                ctx.accounts.commission_account.to_account_info(),
                ctx.accounts.validator_identity.to_account_info(),
                commission_bps,
                epoch,
                force_claim,
            )?;

        emit!(P2CSubscriptionClaimedEvent {
            p2c_subscription_account: p2c_key,
            validator_identity: ctx.accounts.validator_identity.key(),
            commission_account: ctx.accounts.commission_account.key(),
            epoch,
            commission_amount,
            validator_amount,
            paid,
            amount_deducted,
            shortfall,
            force_claim,
            closed,
            deficit: acc.deficit,
            status: acc.status,
        });

        Ok(())
    }

    /// Marks a claimed P2C epoch as `block_reward_converted`.
    /// Auth: manager, record authority, or validator identity (vote node signer).
    pub fn update_p2c_epoch_converted_to_block_reward(
        ctx: Context<UpdateP2CEpochConvertedToBlockReward>,
        epoch: u64,
    ) -> Result<()> {
        UpdateP2CEpochConvertedToBlockReward::auth(&ctx)?;

        let p2c = &mut ctx.accounts.p2c_subscription_account;
        p2c.mark_epoch_converted_to_block_reward(epoch)?;

        emit!(P2CEpochConvertedToBlockRewardEvent {
            p2c_subscription_account: p2c.key(),
            epoch,
            authority: ctx.accounts.signer.key(),
        });

        Ok(())
    }

    /// Manager updates commission, grace, BR flag, optional record authority.
    pub fn update_p2c_subscription_config(
        ctx: Context<UpdateP2CSubscriptionConfig>,
        commission_bps: u16,
        commission_account: Pubkey,
        block_reward_conversion_enabled: bool,
        grace_epochs: Option<u8>,
        record_authority: Option<Pubkey>,
    ) -> Result<()> {
        UpdateP2CSubscriptionConfig::auth(&ctx, commission_bps, commission_account)?;

        let p2c = &mut ctx.accounts.p2c_subscription_account;
        p2c.update_config(
            commission_bps,
            commission_account,
            block_reward_conversion_enabled,
            grace_epochs,
            record_authority,
        )?;

        emit!(P2CSubscriptionConfigUpdatedEvent {
            p2c_subscription_account: p2c.key(),
            commission_bps,
            commission_account,
            block_reward_conversion_enabled,
            grace_epochs: p2c.grace_epochs,
            record_authority: p2c.record_authority,
        });

        Ok(())
    }

    /// Hands a PSA to a new manager; ledger, deficit, status and lamports are untouched.
    /// Current and new manager must both sign, so a mistyped key cannot lock the escrow.
    pub fn update_p2c_manager_authority(ctx: Context<UpdateP2CManagerAuthority>) -> Result<()> {
        UpdateP2CManagerAuthority::auth(&ctx)?;

        let p2c = &mut ctx.accounts.p2c_subscription_account;
        let previous_manager_authority = p2c.manager_authority;
        p2c.manager_authority = ctx.accounts.new_manager_authority.key();
        p2c.validate()?;

        emit!(P2CManagerAuthorityUpdatedEvent {
            p2c_subscription_account: p2c.key(),
            previous_manager_authority,
            manager_authority: p2c.manager_authority,
        });

        Ok(())
    }

    /// Manager adjusts cumulative P2C deficit (manual write-off / admin).
    pub fn update_p2c_deficit(ctx: Context<UpdateP2CDeficit>, update: DeficitUpdate) -> Result<()> {
        UpdateP2CDeficit::auth(&ctx)?;

        let p2c = &mut ctx.accounts.p2c_subscription_account;
        let previous = p2c.deficit;
        p2c.deficit = update.apply(previous)?;

        emit!(P2CDeficitUpdatedEvent {
            p2c_subscription_account: p2c.key(),
            previous_deficit: previous,
            deficit: p2c.deficit,
            update,
            authority: ctx.accounts.manager_authority.key(),
        });

        Ok(())
    }

    /// Funder deposits SOL; escrow deducts up to open `deficit` and pays commission + identity.
    /// Partial clear OK. Fully clearing deficit resets grace to Active.
    pub fn clear_p2c_deficit(ctx: Context<ClearP2CDeficit>, amount: u64) -> Result<()> {
        if amount == 0 {
            return Err(RewardsTooLow.into());
        }
        if ctx.accounts.p2c_subscription_account.deficit == 0 {
            return Err(NoDeficit.into());
        }

        let applied = amount.min(ctx.accounts.p2c_subscription_account.deficit);

        invoke(
            &system_instruction::transfer(
                ctx.accounts.funder.key,
                &ctx.accounts.p2c_subscription_account.key(),
                applied,
            ),
            &[
                ctx.accounts.funder.to_account_info(),
                ctx.accounts.p2c_subscription_account.to_account_info(),
                ctx.accounts.system_program.to_account_info(),
            ],
        )?;

        let p2c = &mut ctx.accounts.p2c_subscription_account;
        let p2c_key = p2c.key();
        let commission_bps = p2c.commission_bps;
        let p2c_info = p2c.to_account_info();
        let acc: &mut P2CSubscriptionAccount = &mut *p2c;

        let (paid, commission_amount, validator_amount) = P2CSubscriptionAccount::clear_deficit(
            &mut acc.deficit,
            &mut acc.unpaid_streak,
            &mut acc.status,
            p2c_info,
            ctx.accounts.commission_account.to_account_info(),
            ctx.accounts.validator_identity.to_account_info(),
            commission_bps,
            applied,
        )?;

        emit!(P2CDeficitClearedEvent {
            p2c_subscription_account: p2c_key,
            funder: ctx.accounts.funder.key(),
            amount_paid: paid,
            commission_amount,
            validator_amount,
            deficit_remaining: acc.deficit,
            status: acc.status,
        });

        Ok(())
    }

    /// Closes P2C escrow; rent + residual to initializer. Manager only.
    pub fn close_p2c_subscription_account(ctx: Context<CloseP2CSubscriptionAccount>) -> Result<()> {
        CloseP2CSubscriptionAccount::auth(&ctx)?;
        Ok(())
    }
}

fn require_epoch_not_future(epoch: u64) -> Result<()> {
    if epoch > Clock::get()?.epoch {
        return Err(ErrorCode::FutureEpochNotAllowed.into());
    }
    Ok(())
}

/// Shared auth for convert-to-block: manager, record authority, or vote **node** identity.
fn auth_manager_record_or_vote_node(
    manager_authority: Pubkey,
    record_authority: Pubkey,
    validator_vote: Pubkey,
    validator_vote_account: &AccountInfo,
    signer: Pubkey,
) -> Result<()> {
    use rakurai_vote_state::VoteState;

    if signer == manager_authority || signer == record_authority {
        return Ok(());
    }

    if validator_vote_account.key() != validator_vote {
        return Err(Unauthorized.into());
    }
    if validator_vote_account.owner != &solana_sdk_ids::vote::ID {
        return Err(Unauthorized.into());
    }
    let node =
        VoteState::deserialize_node_pubkey(validator_vote_account).map_err(|_| Unauthorized)?;
    if node != signer {
        return Err(Unauthorized.into());
    }

    Ok(())
}

fn record_revenue_v1_impl(ctx: Context<RecordRevenueV1>, epoch: u64, amount: u64) -> Result<()> {
    let revenue_key = ctx.accounts.revenue_share_account.key();
    let revenue_share_account = &mut ctx.accounts.revenue_share_account;
    let share_kind = revenue_share_account.share_kind;
    let eviction = revenue_share_account.record_revenue(epoch, amount)?;

    if let Some(evicted) = eviction {
        emit!(RevenueLedgerEvictedToDeficitEvent {
            revenue_share_account: revenue_key,
            share_kind,
            evicted_epoch: evicted.epoch,
            unpaid: evicted.unpaid,
            amount: evicted.amount,
            settled: evicted.settled,
            deficit: revenue_share_account.deficit,
            new_epoch: epoch,
        });
    }

    emit!(RevenueRecordedEvent {
        revenue_share_account: revenue_key,
        share_kind,
        epoch,
        amount,
    });

    Ok(())
}

fn initialize_reward_collection_account_inner(
    config: &RewardDistributionConfigAccount,
    reward_collection_account_pubkey: Pubkey,
    reward_collection_account: &mut RewardCollectionAccount,
    validator_vote_account: &AccountInfo,
    signer: &Pubkey,
    merkle_root_upload_authority: Pubkey,
    block_reward_commission_bps: u16,
    client_commission_account: Pubkey,
    client_commission_bps: u16,
    bump: u8,
) -> Result<()> {
    use rakurai_vote_state::VoteState;

    if block_reward_commission_bps > config.max_commission_bps
        || client_commission_bps > config.max_commission_bps
    {
        return Err(ErrorCode::MaxCommissionFeeBpsExceeded.into());
    }

    if validator_vote_account.owner != &solana_sdk_ids::vote::ID {
        return Err(ErrorCode::Unauthorized.into());
    }

    let node_pubkey = VoteState::deserialize_node_pubkey(validator_vote_account)?;
    if &node_pubkey != signer {
        return Err(ErrorCode::Unauthorized.into());
    }

    let current_epoch = Clock::get()?.epoch;

    reward_collection_account.validator_vote_account = validator_vote_account.key();
    reward_collection_account.creation_epoch = current_epoch;
    reward_collection_account.block_reward_commission_bps = block_reward_commission_bps;
    reward_collection_account.client_commission_bps = client_commission_bps;
    reward_collection_account.client_commission_account = client_commission_account;
    reward_collection_account.merkle_root_upload_authority = merkle_root_upload_authority;
    reward_collection_account.merkle_root = None;
    reward_collection_account.expires_at = current_epoch
        .checked_add(config.num_epochs_valid)
        .ok_or(ErrorCode::ArithmeticError)?;
    reward_collection_account.initializer = *signer;
    reward_collection_account.bump = bump;

    if config.is_mev_commission_enabled() {
        reward_collection_account.client_mev_commission_deducted = Some(0);
    } else {
        reward_collection_account.client_mev_commission_deducted = None;
    }

    reward_collection_account.validate()?;

    emit!(RewardCollectionAccountInitializedEvent {
        reward_collection_account: reward_collection_account_pubkey,
    });

    Ok(())
}

/// Custom errors for Reward Distribution Program instructions.
#[error_code]
pub enum ErrorCode {
    #[msg("Account failed validation.")]
    AccountValidationFailure,

    #[msg("Encountered an arithmetic under/overflow error.")]
    ArithmeticError,

    #[msg("The maximum number of funds to be claimed has been exceeded.")]
    ExceedsMaxClaim,

    #[msg("The maximum number of claims has been exceeded.")]
    ExceedsMaxNumNodes,

    #[msg("The given RewardCollectionAccount has expired.")]
    ExpiredRewardCollectionAccount,

    #[msg("The funds for the given index and RewardCollectionAccount have already been claimed.")]
    FundsAlreadyClaimed,

    #[msg("The given proof is invalid.")]
    InvalidProof,

    #[msg("Validator's commission basis points must be less than or equal to the RewardDistributionConfigAccount account's max_commission_bps.")]
    MaxCommissionFeeBpsExceeded,

    #[msg("The given RewardCollectionAccount is not ready to be closed.")]
    PrematureCloseRewardCollectionAccount,

    #[msg("The given ClaimStatus account is not ready to be closed.")]
    PrematureCloseClaimStatus,

    #[msg("Must wait till at least one epoch after the reward distribution account was created to upload the merkle root.")]
    PrematureMerkleRootUpload,

    #[msg("No merkle root has been uploaded to the given RewardCollectionAccount.")]
    RootNotUploaded,

    #[msg("Unauthorized signer.")]
    Unauthorized,

    #[msg("Total rewards must be greater than 0.")]
    RewardsTooLow,

    #[msg("Client commission account must be equal to the RewardCollectionAccount account's client_commission_account.")]
    InvalidClientCommissionAccount,

    #[msg("MEV commission has already been deducted for this epoch")]
    MevCommissionAlreadyDeducted,

    #[msg("Revenue label must be non-empty.")]
    InvalidRevenueName,

    #[msg("Revenue ledger capacity must be between 1 and the program cap.")]
    InvalidRevenueEpochCapacity,

    #[msg("Epoch entry not found in revenue ledger.")]
    EpochEntryNotFound,

    #[msg("Revenue for this epoch has already been claimed.")]
    EpochAlreadyClaimed,

    #[msg("Revenue can only be claimed after the epoch has ended.")]
    PrematureRevenueClaim,

    #[msg("Revenue for this epoch has not been claimed yet.")]
    EpochNotClaimed,

    #[msg("Revenue for this epoch is already marked converted to block rewards.")]
    EpochAlreadyConvertedToBlockReward,

    #[msg("Tip/mev-share revenue manager is not configured on the reward distribution config.")]
    RevenueManagerNotConfigured,

    #[msg("Rakurai scheduler is not enabled for this validator.")]
    RakuraiSchedulerNotEnabled,

    #[msg("Revenue ledger is full and all entries are unclaimed.")]
    RevenueLedgerFull,

    #[msg("Revenue share account data length does not match the expected layout for this instruction.")]
    InvalidRevenueShareLayout,

    #[msg("P2C epoch fee already recorded for this epoch.")]
    P2CEpochAlreadyRecorded,

    #[msg("P2C subscription still has unclaimed epoch entries and cannot be closed.")]
    P2CHasUnclaimedEpochs,

    #[msg("No outstanding deficit to clear.")]
    NoDeficit,

    #[msg("This instruction is deprecated; use the corresponding v1 instruction.")]
    Deprecated,

    #[msg("Cannot record revenue for a future epoch.")]
    FutureEpochNotAllowed,
}

/// Closes a `ClaimStatus` account and refunds lamports to the payer.
#[derive(Accounts)]
pub struct CloseClaimStatus<'info> {
    /// The global configuration account for Reward Distribution settings.
    #[account(seeds = [RewardDistributionConfigAccount::SEED], bump)]
    pub config: Account<'info, RewardDistributionConfigAccount>,

    /// The [`ClaimStatus`] account associated with the staker's pubkey is closed in this instruction, returning rent to the original payer (`claim_status_payer`).  
    #[account(
        mut,
        close = claim_status_payer,
        constraint = claim_status_payer.key() == claim_status.claim_status_payer
    )]
    pub claim_status: Account<'info, ClaimStatus>,

    /// CHECK: This is checked against claim_status in the constraint
    /// Account that receives the closed account's lamports.
    #[account(mut)]
    pub claim_status_payer: UncheckedAccount<'info>,
}

/// Initializes the reward distribution config with bump and payer.
#[derive(Accounts)]
pub struct Initialize<'info> {
    /// The global configuration account for Reward Distribution settings.
    #[account(
        init,
        seeds = [RewardDistributionConfigAccount::SEED],
        bump,
        payer = initializer,
        space = RewardDistributionConfigAccount::SIZE,
        rent_exempt = enforce
    )]
    pub config: Account<'info, RewardDistributionConfigAccount>,

    pub system_program: Program<'info, System>,

    /// Fee payer for the initialize transaction
    #[account(mut)]
    pub initializer: Signer<'info>,
}

/// Initializes a new reward collection account for a validator at the current epoch (legacy).
#[derive(Accounts)]
#[instruction(
    _merkle_root_upload_authority: Pubkey,
    _block_reward_commission_bps: u16,
    _client_commission_account: Pubkey,
    _client_commission_bps: u16,
    _bump: u8
)]
pub struct InitializeRewardCollectionAccount<'info> {
    /// The global configuration account for Reward Distribution settings.
    pub config: Account<'info, RewardDistributionConfigAccount>,

    #[account(
        init,
        seeds = [
            RewardCollectionAccount::SEED,
            validator_vote_account.key().as_ref(),
            Clock::get().map(|c| c.epoch).unwrap_or_default().to_le_bytes().as_ref(),
        ],
        bump,
        payer = signer,
        space = RewardCollectionAccount::SIZE,
        rent_exempt = enforce
    )]
    pub reward_collection_account: Account<'info, RewardCollectionAccount>,

    /// CHECK: The validator's vote account (used for metadata and on-chain validation).
    pub validator_vote_account: UncheckedAccount<'info>,

    /// CHECK: The validator's identity account (used to derive the PDA and verify authority).
    #[account(mut)]
    pub signer: Signer<'info>,

    pub system_program: Program<'info, System>,
}

/// Initializes a new reward collection account with Rakurai activation checks.
#[derive(Accounts)]
#[instruction(
    _merkle_root_upload_authority: Pubkey,
    _block_reward_commission_bps: u16,
    _client_commission_account: Pubkey,
    _client_commission_bps: u16,
    _bump: u8
)]
pub struct InitializeRewardCollectionAccountV1<'info> {
    /// The global configuration account for Reward Distribution settings.
    pub config: Account<'info, RewardDistributionConfigAccount>,

    #[account(
        init,
        seeds = [
            RewardCollectionAccount::SEED,
            validator_vote_account.key().as_ref(),
            Clock::get().map(|c| c.epoch).unwrap_or_default().to_le_bytes().as_ref(),
        ],
        bump,
        payer = signer,
        space = RewardCollectionAccount::SIZE,
        rent_exempt = enforce
    )]
    pub reward_collection_account: Account<'info, RewardCollectionAccount>,

    #[account(
        seeds = [RakuraiActivationAccount::SEED, signer.key().as_ref()],
        bump = rakurai_activation_account.bump,
        seeds::program = rakurai_activation::ID,
        constraint = rakurai_activation_account.validator_authority == signer.key(),
        constraint = rakurai_activation_account.is_enabled @ RakuraiSchedulerNotEnabled,
    )]
    pub rakurai_activation_account: Account<'info, RakuraiActivationAccount>,

    /// CHECK: The validator's vote account (used for metadata and on-chain validation).
    pub validator_vote_account: UncheckedAccount<'info>,

    /// CHECK: The validator's identity account (used to derive the PDA and verify authority).
    #[account(mut)]
    pub signer: Signer<'info>,

    pub system_program: Program<'info, System>,
}

/// Updates fields in the global reward distribution config.
/// Requires the authority stored in the config to sign.
#[derive(Accounts)]
pub struct UpdateConfig<'info> {
    /// The global configuration account for Reward Distribution settings.
    #[account(mut, rent_exempt = enforce)]
    pub config: Account<'info, RewardDistributionConfigAccount>,

    #[account(mut)]
    pub authority: Signer<'info>,
}

impl UpdateConfig<'_> {
    fn auth(ctx: &Context<UpdateConfig>) -> Result<()> {
        if ctx.accounts.config.authority != ctx.accounts.authority.key() {
            Err(Unauthorized.into())
        } else {
            Ok(())
        }
    }
}

/// Closes the global reward distribution config account.
/// Only the config authority can invoke this instruction.
#[derive(Accounts)]
pub struct CloseConfig<'info> {
    /// The global configuration account for Reward Distribution settings to be closed.
    #[account(
        mut,
        close = signer,
        seeds = [RewardDistributionConfigAccount::SEED],
        bump = config.bump,
        rent_exempt = enforce
    )]
    pub config: Account<'info, RewardDistributionConfigAccount>,

    /// The authority that can close the config account.
    #[account(mut)]
    pub signer: Signer<'info>,
}

impl CloseConfig<'_> {
    fn auth(ctx: &Context<CloseConfig>) -> Result<()> {
        if ctx.accounts.config.authority != ctx.accounts.signer.key() {
            Err(Unauthorized.into())
        } else {
            Ok(())
        }
    }
}

/// Initializes the tips-and-mev-share config singleton.
#[derive(Accounts)]
pub struct InitializeTipsAndMevShareConfig<'info> {
    #[account(
        init,
        seeds = [TipsAndMevShareConfigAccount::SEED],
        bump,
        payer = initializer,
        space = TipsAndMevShareConfigAccount::SIZE,
        rent_exempt = enforce
    )]
    pub tips_and_mev_share_config: Account<'info, TipsAndMevShareConfigAccount>,

    pub system_program: Program<'info, System>,

    #[account(mut)]
    pub initializer: Signer<'info>,
}

/// Updates fields in the tips-and-mev-share config singleton.
#[derive(Accounts)]
pub struct UpdateTipsAndMevShareConfig<'info> {
    #[account(
        mut,
        seeds = [TipsAndMevShareConfigAccount::SEED],
        bump = tips_and_mev_share_config.bump,
        rent_exempt = enforce
    )]
    pub tips_and_mev_share_config: Account<'info, TipsAndMevShareConfigAccount>,

    #[account(mut)]
    pub authority: Signer<'info>,
}

impl UpdateTipsAndMevShareConfig<'_> {
    fn auth(ctx: &Context<UpdateTipsAndMevShareConfig>) -> Result<()> {
        if ctx.accounts.tips_and_mev_share_config.authority != ctx.accounts.authority.key() {
            Err(Unauthorized.into())
        } else {
            Ok(())
        }
    }
}

/// Closes the tips-and-mev-share config account.
#[derive(Accounts)]
pub struct CloseTipsAndMevShareConfig<'info> {
    #[account(
        mut,
        close = signer,
        seeds = [TipsAndMevShareConfigAccount::SEED],
        bump = tips_and_mev_share_config.bump,
        rent_exempt = enforce
    )]
    pub tips_and_mev_share_config: Account<'info, TipsAndMevShareConfigAccount>,

    #[account(mut)]
    pub signer: Signer<'info>,
}

impl CloseTipsAndMevShareConfig<'_> {
    fn auth(ctx: &Context<CloseTipsAndMevShareConfig>) -> Result<()> {
        if ctx.accounts.tips_and_mev_share_config.authority != ctx.accounts.signer.key() {
            Err(Unauthorized.into())
        } else {
            Ok(())
        }
    }
}

/// Initializes the P2C config singleton.
#[derive(Accounts)]
pub struct InitializeP2CConfig<'info> {
    #[account(
        init,
        seeds = [P2CConfigAccount::SEED],
        bump,
        payer = initializer,
        space = P2CConfigAccount::SIZE,
        rent_exempt = enforce
    )]
    pub p2c_config: Account<'info, P2CConfigAccount>,

    pub system_program: Program<'info, System>,

    #[account(mut)]
    pub initializer: Signer<'info>,
}

/// Updates fields in the P2C config singleton.
#[derive(Accounts)]
pub struct UpdateP2CConfig<'info> {
    #[account(
        mut,
        seeds = [P2CConfigAccount::SEED],
        bump = p2c_config.bump,
        rent_exempt = enforce
    )]
    pub p2c_config: Account<'info, P2CConfigAccount>,

    #[account(mut)]
    pub authority: Signer<'info>,
}

impl UpdateP2CConfig<'_> {
    fn auth(ctx: &Context<UpdateP2CConfig>) -> Result<()> {
        if ctx.accounts.p2c_config.authority != ctx.accounts.authority.key() {
            Err(Unauthorized.into())
        } else {
            Ok(())
        }
    }
}

/// Closes the P2C config account.
#[derive(Accounts)]
pub struct CloseP2CConfig<'info> {
    #[account(
        mut,
        close = signer,
        seeds = [P2CConfigAccount::SEED],
        bump = p2c_config.bump,
        rent_exempt = enforce
    )]
    pub p2c_config: Account<'info, P2CConfigAccount>,

    #[account(mut)]
    pub signer: Signer<'info>,
}

impl CloseP2CConfig<'_> {
    fn auth(ctx: &Context<CloseP2CConfig>) -> Result<()> {
        if ctx.accounts.p2c_config.authority != ctx.accounts.signer.key() {
            Err(Unauthorized.into())
        } else {
            Ok(())
        }
    }
}

/// Instruction to close a reward collection account after the epoch has ended.
#[derive(Accounts)]
#[instruction(epoch: u64)]
pub struct CloseRewardCollectionAccount<'info> {
    /// The global configuration account for Reward Distribution settings.
    pub config: Account<'info, RewardDistributionConfigAccount>,

    /// CHECK:
    #[account(mut)]
    pub initializer: UncheckedAccount<'info>,

    #[account(
        mut,
        close = validator_vote_account,
        seeds = [
            RewardCollectionAccount::SEED,
            validator_vote_account.key().as_ref(),
            epoch.to_le_bytes().as_ref(),
        ],
        bump = reward_collection_account.bump,
    )]
    pub reward_collection_account: Account<'info, RewardCollectionAccount>,

    /// CHECK: safe see auth fn
    #[account(mut)]
    pub validator_vote_account: UncheckedAccount<'info>,

    #[account(mut)]
    pub signer: Signer<'info>,
}

impl CloseRewardCollectionAccount<'_> {
    fn auth(ctx: &Context<CloseRewardCollectionAccount>) -> Result<()> {
        if ctx.accounts.reward_collection_account.initializer != ctx.accounts.initializer.key() {
            Err(Unauthorized.into())
        } else {
            Ok(())
        }
    }
}

/// Instruction to claim a portion of the reward collection.
/// A new `ClaimStatus` account is created to prevent double claims.
#[derive(Accounts)]
#[instruction(_bump: u8, _amount: u64, _proof: Vec<[u8; 32]>)]
pub struct Claim<'info> {
    #[account(mut, rent_exempt = enforce)]
    pub reward_collection_account: Account<'info, RewardCollectionAccount>,

    /// Status of the claim. Used to prevent the same party from claiming multiple times.
    #[account(
        init,
        rent_exempt = enforce,
        seeds = [
            ClaimStatus::SEED,
            claimant.key().as_ref(),
            reward_collection_account.key().as_ref()
        ],
        bump,
        space = ClaimStatus::SIZE,
        payer = payer
    )]
    pub claim_status: Account<'info, ClaimStatus>,

    /// CHECK: This is safe.
    /// Receiver of the funds.
    #[account(mut)]
    pub claimant: UncheckedAccount<'info>,

    /// Fee payer for the claim transaction.
    #[account(mut)]
    pub payer: Signer<'info>,

    pub system_program: Program<'info, System>,
}

/// Accounts required to upload a Merkle root for reward distribution.
#[derive(Accounts)]
pub struct UploadMerkleRoot<'info> {
    /// The global configuration account for Reward Distribution settings.
    pub config: Account<'info, RewardDistributionConfigAccount>,

    #[account(mut, rent_exempt = enforce)]
    pub reward_collection_account: Account<'info, RewardCollectionAccount>,

    #[account(mut)]
    pub merkle_root_upload_authority: Signer<'info>,
}

impl UploadMerkleRoot<'_> {
    fn auth(ctx: &Context<UploadMerkleRoot>) -> Result<()> {
        if ctx.accounts.merkle_root_upload_authority.key()
            != ctx
                .accounts
                .reward_collection_account
                .merkle_root_upload_authority
        {
            Err(Unauthorized.into())
        } else {
            Ok(())
        }
    }
}

/// Accounts required to transfer staker rewards with client commission applied.
#[derive(Accounts)]
pub struct TransferStakerRewards<'info> {
    /// CHECK:
    #[account(mut)]
    pub client_commission_account: UncheckedAccount<'info>,

    #[account(mut, rent_exempt = enforce)]
    pub reward_collection_account: Account<'info, RewardCollectionAccount>,

    pub system_program: Program<'info, System>,

    #[account(mut)]
    pub signer: Signer<'info>,
}

impl TransferStakerRewards<'_> {
    fn auth(ctx: &Context<TransferStakerRewards>) -> Result<()> {
        if ctx.accounts.signer.key() != ctx.accounts.reward_collection_account.initializer {
            Err(Unauthorized.into())
        } else if ctx.accounts.client_commission_account.key()
            != ctx
                .accounts
                .reward_collection_account
                .client_commission_account
        {
            Err(InvalidClientCommissionAccount.into())
        } else {
            Ok(())
        }
    }
}

/// Accounts required to transfer mev commission with client commission applied.
#[derive(Accounts)]
pub struct TransferClientCommissionOnMevCommission<'info> {
    /// CHECK:
    #[account(mut)]
    pub client_commission_account: UncheckedAccount<'info>,

    #[account(mut, rent_exempt = enforce)]
    pub reward_collection_account: Account<'info, RewardCollectionAccount>,

    pub system_program: Program<'info, System>,

    #[account(mut)]
    pub signer: Signer<'info>,
}

impl TransferClientCommissionOnMevCommission<'_> {
    fn auth(ctx: &Context<TransferClientCommissionOnMevCommission>) -> Result<()> {
        if ctx.accounts.signer.key() != ctx.accounts.reward_collection_account.initializer {
            Err(Unauthorized.into())
        } else if ctx.accounts.client_commission_account.key()
            != ctx
                .accounts
                .reward_collection_account
                .client_commission_account
        {
            Err(InvalidClientCommissionAccount.into())
        } else {
            Ok(())
        }
    }
}

/// Initializes a revenue share vault PDA (tip or mev-share).
#[derive(Accounts)]
#[instruction(share_kind: RevenueKind, name: [u8; 32], _record_authority: Pubkey, max_epoch_entries: u8, _commission_bps: u16, _commission_account: Pubkey, _bump: u8)]
pub struct InitializeRevenueShareAccount<'info> {
    #[account(
        init,
        payer = payer,
        space = RevenueShareAccount::space_for(max_epoch_entries as usize),
        seeds = [
            RevenueShareAccount::SEED,
            share_kind.seed(),
            name.as_ref(),
            validator_vote_account.key().as_ref(),
        ],
        bump,
    )]
    pub revenue_share_account: Account<'info, RevenueShareAccount>,

    #[account(
        seeds = [RewardDistributionConfigAccount::SEED],
        bump = config.bump,
    )]
    pub config: Account<'info, RewardDistributionConfigAccount>,

    #[account(
        seeds = [RakuraiActivationAccount::SEED, rakurai_activation_account.validator_authority.as_ref()],
        bump = rakurai_activation_account.bump,
        seeds::program = rakurai_activation::ID,
        constraint = rakurai_activation_account.is_enabled @ RakuraiSchedulerNotEnabled,
    )]
    pub rakurai_activation_account: Account<'info, RakuraiActivationAccount>,

    /// CHECK: validator vote account used in PDA seeds; node must match RAA validator authority.
    pub validator_vote_account: UncheckedAccount<'info>,

    #[account(mut)]
    pub payer: Signer<'info>,

    pub system_program: Program<'info, System>,
}

impl InitializeRevenueShareAccount<'_> {
    #[allow(dead_code)]
    fn auth(
        ctx: &Context<InitializeRevenueShareAccount>,
        name: [u8; 32],
        record_authority: Pubkey,
        max_epoch_entries: u8,
        commission_bps: u16,
        commission_account: Pubkey,
    ) -> Result<()> {
        use rakurai_vote_state::VoteState;

        if ctx.accounts.validator_vote_account.owner != &solana_sdk_ids::vote::ID {
            return Err(Unauthorized.into());
        }

        let node_pubkey = VoteState::deserialize_node_pubkey(&ctx.accounts.validator_vote_account)
            .map_err(|_| Unauthorized)?;
        if node_pubkey != ctx.accounts.rakurai_activation_account.validator_authority {
            return Err(Unauthorized.into());
        }

        RevenueShareAccount::validate_init_params(
            name,
            record_authority,
            max_epoch_entries,
            commission_bps,
            commission_account,
            ctx.accounts.config.max_commission_bps,
        )
    }
}

/// Initializes a TCAV1 vault PDA using tips-and-mev-share config defaults (`REVENUE_SHARE_V1`).
#[derive(Accounts)]
#[instruction(share_kind: RevenueKind, name: [u8; 32], _record_authority: Pubkey, _bump: u8)]
pub struct InitializeRevenueShareAccountV1<'info> {
    #[account(
        init,
        payer = payer,
        space = tips_and_mev_share_config.space_for_share_kind(share_kind),
        seeds = [
            RevenueShareAccountV1::SEED,
            share_kind.seed(),
            name.as_ref(),
            validator_vote_account.key().as_ref(),
        ],
        bump,
    )]
    pub revenue_share_account: Account<'info, RevenueShareAccountV1>,

    #[account(
        seeds = [TipsAndMevShareConfigAccount::SEED],
        bump = tips_and_mev_share_config.bump,
    )]
    pub tips_and_mev_share_config: Account<'info, TipsAndMevShareConfigAccount>,

    #[account(
        seeds = [RakuraiActivationAccount::SEED, rakurai_activation_account.validator_authority.as_ref()],
        bump = rakurai_activation_account.bump,
        seeds::program = rakurai_activation::ID,
        constraint = rakurai_activation_account.is_enabled @ RakuraiSchedulerNotEnabled,
    )]
    pub rakurai_activation_account: Account<'info, RakuraiActivationAccount>,

    /// CHECK: validator vote account used in PDA seeds; node must match RAA validator authority.
    pub validator_vote_account: UncheckedAccount<'info>,

    #[account(mut)]
    pub payer: Signer<'info>,

    pub system_program: Program<'info, System>,
}

impl InitializeRevenueShareAccountV1<'_> {
    fn auth(
        ctx: &Context<InitializeRevenueShareAccountV1>,
        name: [u8; 32],
        record_authority: Pubkey,
        max_epoch_entries: u8,
        commission_bps: u16,
        commission_account: Pubkey,
    ) -> Result<()> {
        use rakurai_vote_state::VoteState;

        if ctx.accounts.validator_vote_account.owner != &solana_sdk_ids::vote::ID {
            return Err(Unauthorized.into());
        }

        let node_pubkey = VoteState::deserialize_node_pubkey(&ctx.accounts.validator_vote_account)
            .map_err(|_| Unauthorized)?;
        if node_pubkey != ctx.accounts.rakurai_activation_account.validator_authority {
            return Err(Unauthorized.into());
        }

        RevenueShareAccountV1::validate_init_params(
            name,
            record_authority,
            max_epoch_entries,
            commission_bps,
            commission_account,
            10_000,
        )
    }
}

/// Records revenue on a legacy TCA/MCA.
#[derive(Accounts)]
pub struct RecordRevenue<'info> {
    #[account(mut)]
    pub revenue_share_account: Account<'info, RevenueShareAccount>,

    pub record_authority: Signer<'info>,
}

impl RecordRevenue<'_> {
    fn auth(ctx: &Context<RecordRevenue>) -> Result<()> {
        ctx.accounts
            .revenue_share_account
            .auth_record_signer(ctx.accounts.record_authority.key())
    }
}

/// Records revenue on a TCAV1 vault.
#[derive(Accounts)]
pub struct RecordRevenueV1<'info> {
    #[account(mut)]
    pub revenue_share_account: Account<'info, RevenueShareAccountV1>,

    pub record_authority: Signer<'info>,
}

impl RecordRevenueV1<'_> {
    fn auth(ctx: &Context<RecordRevenueV1>) -> Result<()> {
        ctx.accounts
            .revenue_share_account
            .auth_record_signer(ctx.accounts.record_authority.key())
    }
}

/// Record + settle SOL on a TCAV1 / MCAV1 vault.
#[derive(Accounts)]
pub struct RecordAndTransfer<'info> {
    #[account(mut)]
    pub revenue_share_account: Account<'info, RevenueShareAccountV1>,

    pub record_authority: Signer<'info>,

    /// Funds the settle transfer (may equal `record_authority`).
    #[account(mut)]
    pub payer: Signer<'info>,

    pub system_program: Program<'info, System>,
}

impl RecordAndTransfer<'_> {
    fn auth(ctx: &Context<RecordAndTransfer>) -> Result<()> {
        ctx.accounts
            .revenue_share_account
            .auth_record_signer(ctx.accounts.record_authority.key())
    }
}

/// Settles SOL into a TCAV1 vault for an epoch. Any payer.
#[derive(Accounts)]
#[instruction(epoch: u64, amount: u64)]
pub struct SettleRevenue<'info> {
    #[account(mut)]
    pub revenue_share_account: Account<'info, RevenueShareAccountV1>,

    #[account(mut)]
    pub payer: Signer<'info>,

    pub system_program: Program<'info, System>,
}

/// Claims revenue on a legacy TCA/MCA.
#[derive(Accounts)]
#[instruction(epoch: u64)]
pub struct ClaimRevenue<'info> {
    #[account(mut)]
    pub revenue_share_account: Account<'info, RevenueShareAccount>,

    /// CHECK: must match revenue account commission destination
    #[account(
        mut,
        constraint = commission_account.key() == revenue_share_account.commission_account,
    )]
    pub commission_account: UncheckedAccount<'info>,

    /// CHECK: validator identity receives the non-commission share of claimed revenue.
    #[account(mut)]
    pub validator_identity: UncheckedAccount<'info>,

    pub manager_authority: Signer<'info>,
}

impl ClaimRevenue<'_> {
    fn auth(ctx: &Context<ClaimRevenue>) -> Result<()> {
        ctx.accounts
            .revenue_share_account
            .auth_manager_signer(ctx.accounts.manager_authority.key())
    }
}

/// Claims revenue on a TCAV1 vault.
#[derive(Accounts)]
#[instruction(epoch: u64)]
pub struct ClaimRevenueV1<'info> {
    #[account(mut)]
    pub revenue_share_account: Account<'info, RevenueShareAccountV1>,

    /// CHECK: must match revenue account commission destination
    #[account(
        mut,
        constraint = commission_account.key() == revenue_share_account.commission_account,
    )]
    pub commission_account: UncheckedAccount<'info>,

    /// CHECK: validator identity receives the non-commission share of claimed revenue.
    #[account(mut)]
    pub validator_identity: UncheckedAccount<'info>,

    pub manager_authority: Signer<'info>,
}

impl ClaimRevenueV1<'_> {
    fn auth(ctx: &Context<ClaimRevenueV1>) -> Result<()> {
        ctx.accounts
            .revenue_share_account
            .auth_manager_signer(ctx.accounts.manager_authority.key())
    }
}

/// Manager claims open deficit from vault prepaid (no funder deposit).
#[derive(Accounts)]
pub struct ClaimDeficitV1<'info> {
    #[account(mut)]
    pub revenue_share_account: Account<'info, RevenueShareAccountV1>,

    /// CHECK: must match vault `commission_account`.
    #[account(
        mut,
        constraint = commission_account.key() == revenue_share_account.commission_account @ Unauthorized
    )]
    pub commission_account: UncheckedAccount<'info>,

    /// CHECK: validator identity receives remainder.
    #[account(mut)]
    pub validator_identity: UncheckedAccount<'info>,

    pub manager_authority: Signer<'info>,
}

impl ClaimDeficitV1<'_> {
    fn auth(ctx: &Context<ClaimDeficitV1>) -> Result<()> {
        ctx.accounts
            .revenue_share_account
            .auth_manager_signer(ctx.accounts.manager_authority.key())
    }
}

/// Sets cumulative deficit on TCAV1 (manager write-off / adjustment).
#[derive(Accounts)]
pub struct UpdateDeficit<'info> {
    #[account(mut)]
    pub revenue_share_account: Account<'info, RevenueShareAccountV1>,

    pub manager_authority: Signer<'info>,
}

impl UpdateDeficit<'_> {
    fn auth(ctx: &Context<UpdateDeficit>) -> Result<()> {
        ctx.accounts
            .revenue_share_account
            .auth_manager_signer(ctx.accounts.manager_authority.key())
    }
}

/// Funder transfers SOL; TCAV1 deducts up to deficit and pays commission + identity.
#[derive(Accounts)]
pub struct ClearDeficitV1<'info> {
    #[account(mut)]
    pub revenue_share_account: Account<'info, RevenueShareAccountV1>,

    /// CHECK: must match vault `commission_account`.
    #[account(
        mut,
        constraint = commission_account.key() == revenue_share_account.commission_account @ Unauthorized
    )]
    pub commission_account: UncheckedAccount<'info>,

    /// CHECK: validator identity receives remainder.
    #[account(mut)]
    pub validator_identity: UncheckedAccount<'info>,

    #[account(mut)]
    pub funder: Signer<'info>,

    pub system_program: Program<'info, System>,
}

/// Marks a claimed epoch as converted to block rewards (`block_reward_converted` false → true).
#[derive(Accounts)]
#[instruction(epoch: u64)]
pub struct UpdateEpochConvertedToBlockReward<'info> {
    #[account(mut)]
    pub revenue_share_account: Account<'info, RevenueShareAccount>,

    /// CHECK: must match `revenue_share_account.validator_vote` when signer is validator identity.
    pub validator_vote_account: UncheckedAccount<'info>,

    pub signer: Signer<'info>,
}

impl UpdateEpochConvertedToBlockReward<'_> {
    fn auth(ctx: &Context<UpdateEpochConvertedToBlockReward>) -> Result<()> {
        let acc = &ctx.accounts.revenue_share_account;
        auth_manager_record_or_vote_node(
            acc.manager_authority,
            acc.record_authority,
            acc.validator_vote,
            &ctx.accounts.validator_vote_account.to_account_info(),
            ctx.accounts.signer.key(),
        )
    }
}

/// Updates revenue share config (`commission_bps`, `commission_account`, `block_reward_conversion_enabled`).
#[derive(Accounts)]
pub struct UpdateRevenueShareConfig<'info> {
    #[account(mut)]
    pub revenue_share_account: Account<'info, RevenueShareAccount>,

    #[account(
        seeds = [RewardDistributionConfigAccount::SEED],
        bump = config.bump,
    )]
    pub config: Account<'info, RewardDistributionConfigAccount>,

    pub manager_authority: Signer<'info>,
}

impl UpdateRevenueShareConfig<'_> {
    fn auth(
        ctx: &Context<UpdateRevenueShareConfig>,
        commission_bps: u16,
        commission_account: Pubkey,
    ) -> Result<()> {
        ctx.accounts
            .revenue_share_account
            .auth_manager_signer(ctx.accounts.manager_authority.key())?;
        validate_commission(
            commission_bps,
            commission_account,
            ctx.accounts.config.max_commission_bps,
        )
    }
}

/// Closes a legacy revenue share account (`REVENUE_SHARE`).
#[derive(Accounts)]
pub struct CloseRevenueShareAccount<'info> {
    #[account(
        mut,
        close = initializer,
        seeds = [
            RevenueShareAccount::SEED,
            revenue_share_account.share_kind.seed(),
            revenue_share_account.name.as_ref(),
            revenue_share_account.validator_vote.as_ref(),
        ],
        bump = revenue_share_account.bump,
    )]
    pub revenue_share_account: Account<'info, RevenueShareAccount>,

    /// CHECK: receives rent from the closed account; must match stored `initializer`.
    #[account(
        mut,
        constraint = initializer.key() == revenue_share_account.initializer @ Unauthorized,
    )]
    pub initializer: UncheckedAccount<'info>,

    pub authority: Signer<'info>,
}

impl CloseRevenueShareAccount<'_> {
    fn auth(ctx: &Context<CloseRevenueShareAccount>) -> Result<()> {
        ctx.accounts
            .revenue_share_account
            .auth_manager_signer(ctx.accounts.authority.key())
    }
}

/// Closes a TCAV1 revenue share account (`REVENUE_SHARE_V1`).
#[derive(Accounts)]
pub struct CloseRevenueShareAccountV1<'info> {
    #[account(
        mut,
        close = initializer,
        seeds = [
            RevenueShareAccountV1::SEED,
            revenue_share_account.share_kind.seed(),
            revenue_share_account.name.as_ref(),
            revenue_share_account.validator_vote.as_ref(),
        ],
        bump = revenue_share_account.bump,
    )]
    pub revenue_share_account: Account<'info, RevenueShareAccountV1>,

    /// CHECK: receives rent from the closed account; must match stored `initializer`.
    #[account(
        mut,
        constraint = initializer.key() == revenue_share_account.initializer @ Unauthorized,
    )]
    pub initializer: UncheckedAccount<'info>,

    pub authority: Signer<'info>,
}

impl CloseRevenueShareAccountV1<'_> {
    fn auth(ctx: &Context<CloseRevenueShareAccountV1>) -> Result<()> {
        ctx.accounts
            .revenue_share_account
            .auth_manager_signer(ctx.accounts.authority.key())
    }
}

/// Credits TCAV1 ledger `transferred_amount` without a system transfer.
#[derive(Accounts)]
pub struct UpdateTransferredAmount<'info> {
    #[account(mut)]
    pub revenue_share_account: Account<'info, RevenueShareAccountV1>,

    pub authority: Signer<'info>,
}

impl UpdateTransferredAmount<'_> {
    fn auth(ctx: &Context<UpdateTransferredAmount>) -> Result<()> {
        let signer = ctx.accounts.authority.key();
        let acc = &ctx.accounts.revenue_share_account;
        if signer != acc.manager_authority && signer != acc.record_authority {
            return Err(Unauthorized.into());
        }
        Ok(())
    }
}

/// Updates TCAV1 commission / BR conversion config.
#[derive(Accounts)]
pub struct UpdateRevenueShareConfigV1<'info> {
    #[account(mut)]
    pub revenue_share_account: Account<'info, RevenueShareAccountV1>,

    #[account(
        seeds = [RewardDistributionConfigAccount::SEED],
        bump = config.bump,
    )]
    pub config: Account<'info, RewardDistributionConfigAccount>,

    pub manager_authority: Signer<'info>,
}

impl UpdateRevenueShareConfigV1<'_> {
    fn auth(
        ctx: &Context<UpdateRevenueShareConfigV1>,
        commission_bps: u16,
        commission_account: Pubkey,
    ) -> Result<()> {
        ctx.accounts
            .revenue_share_account
            .auth_manager_signer(ctx.accounts.manager_authority.key())?;
        validate_commission(
            commission_bps,
            commission_account,
            ctx.accounts.config.max_commission_bps,
        )
    }
}

/// Transfers TCAV1 / MCAV1 manager authority.
#[derive(Accounts)]
pub struct UpdateManagerAuthorityV1<'info> {
    #[account(mut)]
    pub revenue_share_account: Account<'info, RevenueShareAccountV1>,

    /// Current manager.
    pub manager_authority: Signer<'info>,

    /// Incoming manager; signs to prove the key is held.
    pub new_manager_authority: Signer<'info>,
}

impl UpdateManagerAuthorityV1<'_> {
    fn auth(ctx: &Context<UpdateManagerAuthorityV1>) -> Result<()> {
        ctx.accounts
            .revenue_share_account
            .auth_manager_signer(ctx.accounts.manager_authority.key())
    }
}

/// Marks a claimed TCAV1 epoch as converted to block rewards.
#[derive(Accounts)]
#[instruction(epoch: u64)]
pub struct UpdateEpochConvertedToBlockRewardV1<'info> {
    #[account(mut)]
    pub revenue_share_account: Account<'info, RevenueShareAccountV1>,

    /// CHECK: must match `revenue_share_account.validator_vote` when signer is validator identity.
    pub validator_vote_account: UncheckedAccount<'info>,

    pub signer: Signer<'info>,
}

impl UpdateEpochConvertedToBlockRewardV1<'_> {
    fn auth(ctx: &Context<UpdateEpochConvertedToBlockRewardV1>) -> Result<()> {
        let acc = &ctx.accounts.revenue_share_account;
        auth_manager_record_or_vote_node(
            acc.manager_authority,
            acc.record_authority,
            acc.validator_vote,
            &ctx.accounts.validator_vote_account.to_account_info(),
            ctx.accounts.signer.key(),
        )
    }
}

// ---- P2C subscription account contexts ----

/// Initializes a P2C subscription escrow PDA using [`P2CConfigAccount`] defaults.
/// Any payer may create; manager / record / commission / grace / capacity come from config.
#[derive(Accounts)]
#[instruction(name: [u8; 32], _bump: u8)]
pub struct InitializeP2CSubscriptionAccount<'info> {
    #[account(
        init,
        payer = payer,
        space = p2c_config.space_for_psa(),
        seeds = [
            P2CSubscriptionAccount::SEED,
            name.as_ref(),
            validator_vote_account.key().as_ref(),
        ],
        bump,
    )]
    pub p2c_subscription_account: Account<'info, P2CSubscriptionAccount>,

    #[account(
        seeds = [P2CConfigAccount::SEED],
        bump = p2c_config.bump,
    )]
    pub p2c_config: Account<'info, P2CConfigAccount>,

    /// CHECK: vote key used in PDA seeds.
    pub validator_vote_account: UncheckedAccount<'info>,

    /// Pays rent; stored as `initializer` (residual on close).
    #[account(mut)]
    pub payer: Signer<'info>,

    pub system_program: Program<'info, System>,
}

impl InitializeP2CSubscriptionAccount<'_> {
    fn auth(ctx: &Context<InitializeP2CSubscriptionAccount>, name: [u8; 32]) -> Result<()> {
        if name == [0u8; 32] {
            return Err(ErrorCode::InvalidRevenueName.into());
        }
        // Config already validated at init/update; re-check so a corrupted account cannot init.
        ctx.accounts.p2c_config.validate()
    }
}

#[derive(Accounts)]
pub struct FundP2CSubscription<'info> {
    #[account(mut)]
    pub p2c_subscription_account: Account<'info, P2CSubscriptionAccount>,

    #[account(mut)]
    pub funder: Signer<'info>,

    pub system_program: Program<'info, System>,
}

/// Deposit SOL toward open deficit; deduct and pay commission + validator.
#[derive(Accounts)]
pub struct ClearP2CDeficit<'info> {
    #[account(mut)]
    pub p2c_subscription_account: Account<'info, P2CSubscriptionAccount>,

    /// CHECK: receives commission portion of the deficit clear.
    #[account(
        mut,
        constraint = commission_account.key() == p2c_subscription_account.commission_account @ Unauthorized
    )]
    pub commission_account: UncheckedAccount<'info>,

    /// CHECK: receives remainder of the deficit clear.
    #[account(mut)]
    pub validator_identity: UncheckedAccount<'info>,

    #[account(mut)]
    pub funder: Signer<'info>,

    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct RecordP2CSubscription<'info> {
    #[account(mut)]
    pub p2c_subscription_account: Account<'info, P2CSubscriptionAccount>,

    /// `manager_authority` or `record_authority`.
    pub authority: Signer<'info>,
}

impl RecordP2CSubscription<'_> {
    fn auth(ctx: &Context<RecordP2CSubscription>) -> Result<()> {
        let acc = &ctx.accounts.p2c_subscription_account;
        let signer = ctx.accounts.authority.key();
        if signer == acc.manager_authority || signer == acc.record_authority {
            Ok(())
        } else {
            Err(Unauthorized.into())
        }
    }
}

#[derive(Accounts)]
#[instruction(epoch: u64, force_claim: bool)]
pub struct ClaimEpochP2CSubscription<'info> {
    #[account(mut)]
    pub p2c_subscription_account: Account<'info, P2CSubscriptionAccount>,

    /// CHECK: receives commission portion on claim.
    #[account(
        mut,
        constraint = commission_account.key() == p2c_subscription_account.commission_account @ Unauthorized
    )]
    pub commission_account: UncheckedAccount<'info>,

    /// CHECK: receives remainder on claim (validator identity path).
    #[account(mut)]
    pub validator_identity: UncheckedAccount<'info>,

    pub manager_authority: Signer<'info>,
}

impl ClaimEpochP2CSubscription<'_> {
    fn auth(ctx: &Context<ClaimEpochP2CSubscription>) -> Result<()> {
        ctx.accounts
            .p2c_subscription_account
            .auth_manager_signer(ctx.accounts.manager_authority.key())
    }
}

#[derive(Accounts)]
#[instruction(epoch: u64)]
pub struct UpdateP2CEpochConvertedToBlockReward<'info> {
    #[account(mut)]
    pub p2c_subscription_account: Account<'info, P2CSubscriptionAccount>,

    /// CHECK: must match `validator_vote` when signer is validator identity.
    pub validator_vote_account: UncheckedAccount<'info>,

    pub signer: Signer<'info>,
}

impl UpdateP2CEpochConvertedToBlockReward<'_> {
    fn auth(ctx: &Context<UpdateP2CEpochConvertedToBlockReward>) -> Result<()> {
        let acc = &ctx.accounts.p2c_subscription_account;
        auth_manager_record_or_vote_node(
            acc.manager_authority,
            acc.record_authority,
            acc.validator_vote,
            &ctx.accounts.validator_vote_account.to_account_info(),
            ctx.accounts.signer.key(),
        )
    }
}

#[derive(Accounts)]
pub struct UpdateP2CSubscriptionConfig<'info> {
    #[account(mut)]
    pub p2c_subscription_account: Account<'info, P2CSubscriptionAccount>,

    #[account(
        seeds = [RewardDistributionConfigAccount::SEED],
        bump = config.bump,
    )]
    pub config: Account<'info, RewardDistributionConfigAccount>,

    pub manager_authority: Signer<'info>,
}

impl UpdateP2CSubscriptionConfig<'_> {
    fn auth(
        ctx: &Context<UpdateP2CSubscriptionConfig>,
        commission_bps: u16,
        commission_account: Pubkey,
    ) -> Result<()> {
        ctx.accounts
            .p2c_subscription_account
            .auth_manager_signer(ctx.accounts.manager_authority.key())?;
        validate_commission(
            commission_bps,
            commission_account,
            ctx.accounts.config.max_commission_bps,
        )
    }
}

/// Transfers PSA manager authority.
#[derive(Accounts)]
pub struct UpdateP2CManagerAuthority<'info> {
    #[account(mut)]
    pub p2c_subscription_account: Account<'info, P2CSubscriptionAccount>,

    /// Current manager.
    pub manager_authority: Signer<'info>,

    /// Incoming manager; signs to prove the key is held.
    pub new_manager_authority: Signer<'info>,
}

impl UpdateP2CManagerAuthority<'_> {
    fn auth(ctx: &Context<UpdateP2CManagerAuthority>) -> Result<()> {
        ctx.accounts
            .p2c_subscription_account
            .auth_manager_signer(ctx.accounts.manager_authority.key())
    }
}

#[derive(Accounts)]
pub struct UpdateP2CDeficit<'info> {
    #[account(mut)]
    pub p2c_subscription_account: Account<'info, P2CSubscriptionAccount>,

    pub manager_authority: Signer<'info>,
}

impl UpdateP2CDeficit<'_> {
    fn auth(ctx: &Context<UpdateP2CDeficit>) -> Result<()> {
        ctx.accounts
            .p2c_subscription_account
            .auth_manager_signer(ctx.accounts.manager_authority.key())
    }
}

#[derive(Accounts)]
pub struct CloseP2CSubscriptionAccount<'info> {
    #[account(
        mut,
        close = initializer,
        seeds = [
            P2CSubscriptionAccount::SEED,
            p2c_subscription_account.name.as_ref(),
            p2c_subscription_account.validator_vote.as_ref(),
        ],
        bump = p2c_subscription_account.bump,
    )]
    pub p2c_subscription_account: Account<'info, P2CSubscriptionAccount>,

    /// CHECK: receives rent; must match stored `initializer`.
    #[account(
        mut,
        constraint = initializer.key() == p2c_subscription_account.initializer @ Unauthorized,
    )]
    pub initializer: UncheckedAccount<'info>,

    pub manager_authority: Signer<'info>,
}

impl CloseP2CSubscriptionAccount<'_> {
    fn auth(ctx: &Context<CloseP2CSubscriptionAccount>) -> Result<()> {
        ctx.accounts
            .p2c_subscription_account
            .auth_manager_signer(ctx.accounts.manager_authority.key())?;
        if ctx.accounts.p2c_subscription_account.has_unclaimed_epochs() {
            return Err(ErrorCode::P2CHasUnclaimedEpochs.into());
        }
        Ok(())
    }
}

// Events

// Emitted when a new RewardCollectionAccount is initialized.
#[event]
pub struct RewardCollectionAccountInitializedEvent {
    /// The newly initialized reward colection account.
    pub reward_collection_account: Pubkey,
}

// Emitted when a config value is updated by an authorized entity.
#[event]
pub struct ConfigUpdatedEvent {
    /// Who updated it.
    authority: Pubkey,
}

#[event]
pub struct ConfigClosedEvent {
    /// Authority that closed the config account.
    pub authority: Pubkey,
    /// Amount of lamports reclaimed.
    pub lamports_reclaimed: u64,
}

#[event]
pub struct TipsAndMevShareConfigUpdatedEvent {
    pub authority: Pubkey,
}

#[event]
pub struct TipsAndMevShareConfigClosedEvent {
    pub authority: Pubkey,
    pub lamports_reclaimed: u64,
}

#[event]
pub struct P2CConfigUpdatedEvent {
    pub authority: Pubkey,
}

#[event]
pub struct P2CConfigClosedEvent {
    pub authority: Pubkey,
    pub lamports_reclaimed: u64,
}

// Emitted when a user successfully claims rewards from a reward account.
#[event]
pub struct ClaimedEvent {
    /// [RewardCollectionAccount] claimed from.
    pub reward_collection_account: Pubkey,

    /// User that paid for the claim, may or may not be the same as claimant.
    pub payer: Pubkey,

    /// Account that received the funds.
    pub claimant: Pubkey,

    /// Amount of funds to distribute.
    pub amount: u64,
}

// Emitted when a Merkle root is uploaded to a reward account.
#[event]
pub struct MerkleRootUploadedEvent {
    /// Who uploaded the root.
    pub merkle_root_upload_authority: Pubkey,

    /// Where the root was uploaded to.
    pub reward_collection_account: Pubkey,
}

/// Emitted when staker rewards are transferred after deducting commission.
#[event]
pub struct StakerRewardsTransferredEvent {
    // Total rewards for the last leader turn
    pub total_rewards: u64,
    // Commission amount sent to client
    pub client_commission_amount: u64,
    // Remaining rewards sent to [RewardCollectionAccount]
    pub staker_rewards: u64,
}

/// Emitted when client commission on MEV rewards is transferred.
#[event]
pub struct MevCommissionTransferredEvent {
    // Total MEV rewards earned
    pub mev_rewards: u64,
    // Amount deducted as client commission for total mev rewards.
    pub commission_amount: u64,
}

// Emitted when a reward collection account is closed and unclaimed funds are returned.
#[event]
pub struct RewardCollectionAccountClosedEvent {
    /// Account where unclaimed funds were transferred to.
    pub initializer: Pubkey,

    /// [RewardCollectionAccount] closed.
    pub reward_collection_account: Pubkey,

    /// Unclaimed amount transferred.
    pub expired_amount: u64,
}

// Emitted when a user's ClaimStatus account is closed and remaining funds are returned.
#[event]
pub struct ClaimStatusClosedEvent {
    /// Account where funds were transferred to.
    pub claim_status_payer: Pubkey,

    /// [ClaimStatus] account that was closed.
    pub claim_status_account: Pubkey,
}

#[event]
pub struct RevenueShareAccountInitializedEvent {
    pub revenue_share_account: Pubkey,
    pub share_kind: RevenueKind,
    pub name: [u8; 32],
    pub validator_vote: Pubkey,
    pub initializer: Pubkey,
    pub manager_authority: Pubkey,
    pub record_authority: Pubkey,
    pub max_epoch_entries: u8,
    pub commission_bps: u16,
    pub commission_account: Pubkey,
}

#[event]
pub struct RevenueRecordedEvent {
    pub revenue_share_account: Pubkey,
    pub share_kind: RevenueKind,
    pub epoch: u64,
    pub amount: u64,
}

/// Emitted when a full TCAV1/MCAV1 ledger evicts an unclaimed epoch into account `deficit`.
#[event]
pub struct RevenueLedgerEvictedToDeficitEvent {
    pub revenue_share_account: Pubkey,
    pub share_kind: RevenueKind,
    pub evicted_epoch: u64,
    pub unpaid: u64,
    pub amount: u64,
    pub settled: u64,
    pub deficit: u64,
    pub new_epoch: u64,
}

#[event]
pub struct RevenueSettledEvent {
    pub revenue_share_account: Pubkey,
    pub share_kind: RevenueKind,
    pub epoch: u64,
    pub amount: u64,
    pub payer: Pubkey,
    pub transferred_amount: u64,
}

#[event]
pub struct RevenueTransferredAmountUpdatedEvent {
    pub revenue_share_account: Pubkey,
    pub share_kind: RevenueKind,
    pub epoch: u64,
    pub amount: u64,
    pub transferred_amount: u64,
    pub authority: Pubkey,
}

#[event]
pub struct RevenueClaimedEvent {
    pub revenue_share_account: Pubkey,
    pub share_kind: RevenueKind,
    pub validator_identity: Pubkey,
    pub commission_account: Pubkey,
    pub epoch: u64,
    pub commission_amount: u64,
    pub validator_amount: u64,
    pub claimable: u64,
    pub shortfall: u64,
    pub deficit: u64,
}

#[event]
pub struct RevenueDeficitUpdatedEvent {
    pub revenue_share_account: Pubkey,
    pub share_kind: RevenueKind,
    pub previous_deficit: u64,
    pub deficit: u64,
    pub update: DeficitUpdate,
    pub authority: Pubkey,
}

#[event]
pub struct RevenueDeficitClearedEvent {
    pub revenue_share_account: Pubkey,
    pub share_kind: RevenueKind,
    pub funder: Pubkey,
    pub amount_paid: u64,
    pub commission_amount: u64,
    pub validator_amount: u64,
    pub deficit_remaining: u64,
}

#[event]
pub struct RevenueShareConfigUpdatedEvent {
    pub revenue_share_account: Pubkey,
    pub share_kind: RevenueKind,
    pub commission_bps: u16,
    pub commission_account: Pubkey,
    pub block_reward_conversion_enabled: bool,
    pub record_authority: Pubkey,
}

#[event]
pub struct RevenueManagerAuthorityUpdatedEvent {
    pub revenue_share_account: Pubkey,
    pub share_kind: RevenueKind,
    pub previous_manager_authority: Pubkey,
    pub manager_authority: Pubkey,
}

#[event]
pub struct RevenueEpochConvertedToBlockRewardUpdatedEvent {
    pub revenue_share_account: Pubkey,
    pub share_kind: RevenueKind,
    pub epoch: u64,
    pub authority: Pubkey,
}

#[event]
pub struct P2CSubscriptionInitializedEvent {
    pub p2c_subscription_account: Pubkey,
    pub name: [u8; 32],
    pub validator_vote: Pubkey,
    pub manager_authority: Pubkey,
    pub record_authority: Pubkey,
    pub max_epoch_entries: u8,
    pub commission_bps: u16,
    pub commission_account: Pubkey,
    pub grace_epochs: u8,
}

#[event]
pub struct P2CSubscriptionFundedEvent {
    pub p2c_subscription_account: Pubkey,
    pub funder: Pubkey,
    pub amount: u64,
}

#[event]
pub struct P2CSubscriptionRecordedEvent {
    pub p2c_subscription_account: Pubkey,
    pub epoch: u64,
    pub updates: u64,
    pub recorded_amount: u64,
}

/// Emitted when a full PSA ledger evicts an unclaimed epoch into account `deficit`.
#[event]
pub struct P2CLedgerEvictedToDeficitEvent {
    pub p2c_subscription_account: Pubkey,
    pub evicted_epoch: u64,
    pub unpaid: u64,
    pub amount: u64,
    pub settled: u64,
    pub deficit: u64,
    pub new_epoch: u64,
}

#[event]
pub struct P2CSubscriptionClaimedEvent {
    pub p2c_subscription_account: Pubkey,
    pub validator_identity: Pubkey,
    pub commission_account: Pubkey,
    pub epoch: u64,
    pub commission_amount: u64,
    pub validator_amount: u64,
    /// Lamports paid this instruction.
    pub paid: u64,
    /// Running total paid for the epoch.
    pub amount_deducted: u64,
    /// Written to deficit only when `closed` (full pay or force_claim).
    pub shortfall: u64,
    pub force_claim: bool,
    /// Epoch marked claimed this instruction.
    pub closed: bool,
    pub deficit: u64,
    pub status: P2CSubscriptionStatus,
}

#[event]
pub struct P2CEpochConvertedToBlockRewardEvent {
    pub p2c_subscription_account: Pubkey,
    pub epoch: u64,
    pub authority: Pubkey,
}

#[event]
pub struct P2CSubscriptionConfigUpdatedEvent {
    pub p2c_subscription_account: Pubkey,
    pub commission_bps: u16,
    pub commission_account: Pubkey,
    pub block_reward_conversion_enabled: bool,
    pub grace_epochs: u8,
    pub record_authority: Pubkey,
}

#[event]
pub struct P2CManagerAuthorityUpdatedEvent {
    pub p2c_subscription_account: Pubkey,
    pub previous_manager_authority: Pubkey,
    pub manager_authority: Pubkey,
}

#[event]
pub struct P2CDeficitUpdatedEvent {
    pub p2c_subscription_account: Pubkey,
    pub previous_deficit: u64,
    pub deficit: u64,
    pub update: DeficitUpdate,
    pub authority: Pubkey,
}

#[event]
pub struct P2CDeficitClearedEvent {
    pub p2c_subscription_account: Pubkey,
    pub funder: Pubkey,
    pub amount_paid: u64,
    pub commission_amount: u64,
    pub validator_amount: u64,
    pub deficit_remaining: u64,
    pub status: P2CSubscriptionStatus,
}
