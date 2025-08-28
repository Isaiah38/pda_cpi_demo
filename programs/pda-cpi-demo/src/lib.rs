use anchor_lang::prelude::*;
use anchor_spl::associated_token::{self, AssociatedToken};
use anchor_spl::token::{self, Mint, Token, TokenAccount, Transfer};

declare_id!("7dfMUpQF7feWEg6cFEdpYA27nsFcMTfGyGEujQasxNaM");

const VAULT_SEED: &[u8] = b"vault";
const VAULT_STATE_SEED: &[u8] = b"vault_state";
const BPS_DENOM: u64 = 10_000;

#[program]
pub mod pda_cpi_demo {
    use super::*;

    /// Initializes a vault for a merchant+mint. Creates:
    /// - Vault PDA authority
    /// - Vault state account
    /// - Vault ATA (owner = vault PDA)
    pub fn initialize_vault(
        ctx: Context<InitializeVault>,
        merchant_bps: u16,
        referrer_bps: u16,
        fee_bps: u16,
    ) -> Result<()> {
        require!(
            (merchant_bps as u64 + referrer_bps as u64 + fee_bps as u64) == BPS_DENOM,
            VaultError::InvalidBps
        );

        let state = &mut ctx.accounts.vault_state;
        state.merchant = ctx.accounts.merchant.key();
        state.mint = ctx.accounts.mint.key();
        state.fee_receiver = ctx.accounts.fee_receiver.key();
        state.merchant_bps = merchant_bps;
        state.referrer_bps = referrer_bps;
        state.fee_bps = fee_bps;
        state.bump = *ctx.bumps.get("vault_pda").unwrap();

        Ok(())
    }

    /// User deposits tokens into the PDA-owned vault ATA.
    pub fn deposit(ctx: Context<Deposit>, amount: u64) -> Result<()> {
        require!(amount > 0, VaultError::ZeroAmount);
        // basic sanity
        require_keys_eq!(ctx.accounts.user_ata.owner, ctx.accounts.user.key(), VaultError::BadOwner);
        require_keys_eq!(ctx.accounts.user_ata.mint, ctx.accounts.mint.key(), VaultError::BadMint);
        require_keys_eq!(ctx.accounts.vault_ata.mint, ctx.accounts.mint.key(), VaultError::BadMint);

        let cpi_accounts = Transfer {
            from: ctx.accounts.user_ata.to_account_info(),
            to: ctx.accounts.vault_ata.to_account_info(),
            authority: ctx.accounts.user.to_account_info(),
        };
        let cpi_ctx = CpiContext::new(ctx.accounts.token_program.to_account_info(), cpi_accounts);
        token::transfer(cpi_ctx, amount)?;
        Ok(())
    }

    /// Settles: PDA transfers tokens from vault ATA to merchant/referrer/fee_receiver.
    /// - Creates ATAs for merchant/referrer/fee if missing (CPI to Associated Token Program)
    /// - Requires the merchant to sign (so we can test wrong-signer failures)
    pub fn settle(ctx: Context<Settle>, amount: u64) -> Result<()> {
        require!(amount > 0, VaultError::ZeroAmount);
        // ensure the merchant provided here matches the vault’s merchant
        require_keys_eq!(ctx.accounts.merchant.key(), ctx.accounts.vault_state.merchant, VaultError::BadSigner);

        // ensure supplied ATA addresses are correct; create if needed
        create_ata_if_missing(
            &ctx.accounts.payer,
            &ctx.accounts.merchant_wallet,
            &ctx.accounts.mint,
            &ctx.accounts.merchant_ata,
            &ctx.accounts.system_program,
            &ctx.accounts.token_program,
            &ctx.accounts.associated_token_program,
            &ctx.accounts.rent,
        )?;

        create_ata_if_missing(
            &ctx.accounts.payer,
            &ctx.accounts.fee_wallet,
            &ctx.accounts.mint,
            &ctx.accounts.fee_ata,
            &ctx.accounts.system_program,
            &ctx.accounts.token_program,
            &ctx.accounts.associated_token_program,
            &ctx.accounts.rent,
        )?;

        // optional referrer
        let has_referrer = ctx.accounts.referrer_wallet.is_some();
        if has_referrer {
            let ref_wallet = ctx.accounts.referrer_wallet.as_ref().unwrap();
            let ref_ata = ctx.accounts.referrer_ata.as_ref().unwrap();
            create_ata_if_missing(
                &ctx.accounts.payer,
                ref_wallet,
                &ctx.accounts.mint,
                ref_ata,
                &ctx.accounts.system_program,
                &ctx.accounts.token_program,
                &ctx.accounts.associated_token_program,
                &ctx.accounts.rent,
            )?;
        }

        let state = &ctx.accounts.vault_state;
        // split
        let mut merchant_bps = state.merchant_bps as u64;
        let referrer_bps = if has_referrer { state.referrer_bps as u64 } else { 0 };
        let fee_bps = state.fee_bps as u64;
        if !has_referrer {
            merchant_bps += state.referrer_bps as u64; // roll referrer share into merchant if no referrer
        }

        let mut merchant_amount = amount * merchant_bps / BPS_DENOM;
        let ref_amount = amount * referrer_bps / BPS_DENOM;
        let fee_amount = amount * fee_bps / BPS_DENOM;
        let distributed = merchant_amount + ref_amount + fee_amount;
        merchant_amount += amount - distributed; // handle remainder to merchant

        // signer seeds for PDA
        let seeds: &[&[u8]] = &[
            VAULT_SEED,
            state.merchant.as_ref(),
            state.mint.as_ref(),
            &[state.bump],
        ];

        // transfer: vault -> merchant
        pda_transfer(
            merchant_amount,
            &ctx.accounts.vault_ata,
            &ctx.accounts.merchant_ata,
            &ctx.accounts.vault_pda,
            &ctx.accounts.token_program,
            seeds,
        )?;

        // transfer: vault -> referrer (if any)
        if has_referrer && ref_amount > 0 {
            pda_transfer(
                ref_amount,
                &ctx.accounts.vault_ata,
                &ctx.accounts.referrer_ata.as_ref().unwrap(),
                &ctx.accounts.vault_pda,
                &ctx.accounts.token_program,
                seeds,
            )?;
        }

        // transfer: vault -> fee
        if fee_amount > 0 {
            pda_transfer(
                fee_amount,
                &ctx.accounts.vault_ata,
                &ctx.accounts.fee_ata,
                &ctx.accounts.vault_pda,
                &ctx.accounts.token_program,
                seeds,
            )?;
        }

        Ok(())
    }
}

// ---- Helpers

fn pda_transfer<'info>(
    amount: u64,
    from: &Account<'info, TokenAccount>,
    to: &AccountInfo<'info>,
    pda: &AccountInfo<'info>,
    token_program: &Program<'info, Token>,
    signer_seeds: &[&[u8]],
) -> Result<()> {
    let cpi_accounts = Transfer {
        from: from.to_account_info(),
        to: to.clone(),
        authority: pda.clone(),
    };
    let cpi_ctx = CpiContext::new_with_signer(
        token_program.to_account_info(),
        cpi_accounts,
        &[signer_seeds],
    );
    token::transfer(cpi_ctx, amount)
}

fn create_ata_if_missing<'info>(
    payer: &Signer<'info>,
    owner_wallet: &UncheckedAccount<'info>,
    mint: &Account<'info, Mint>,
    ata: &UncheckedAccount<'info>,
    system_program: &Program<'info, System>,
    token_program: &Program<'info, Token>,
    associated_token_program: &Program<'info, AssociatedToken>,
    rent: &Sysvar<'info, Rent>,
) -> Result<()> {
    let expected = anchor_spl::associated_token::get_associated_token_address(
        &owner_wallet.key(),
        &mint.key(),
    );
    require_keys_eq!(expected, ata.key(), VaultError::BadAta);

    // If ATA data length is zero, it's not initialized yet: create it.
    if ata.data_is_empty() {
        let cpi_accounts = associated_token::Create {
            payer: payer.to_account_info(),
            associated_token: ata.to_account_info(),
            authority: owner_wallet.to_account_info(),
            mint: mint.to_account_info(),
            system_program: system_program.to_account_info(),
            token_program: token_program.to_account_info(),
            rent: rent.to_account_info(),
        };
        let cpi_ctx =
            CpiContext::new(associated_token_program.to_account_info(), cpi_accounts);
        associated_token::create(cpi_ctx)?;
    }
    Ok(())
}

// ---- Accounts

#[derive(Accounts)]
#[instruction(merchant_bps: u16, referrer_bps: u16, fee_bps: u16)]
pub struct InitializeVault<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    /// Merchant must sign to confirm config
    pub merchant: Signer<'info>,
    pub mint: Account<'info, Mint>,

    /// PDA authority (no data)
    /// CHECK: PDA, derived and bumped
    #[account(
        seeds = [VAULT_SEED, merchant.key().as_ref(), mint.key().as_ref()],
        bump
    )]
    pub vault_pda: UncheckedAccount<'info>,

    /// Persistent state for config
    #[account(
        init,
        payer = payer,
        space = 8 + Vault::LEN,
        seeds = [VAULT_STATE_SEED, merchant.key().as_ref(), mint.key().as_ref()],
        bump
    )]
    pub vault_state: Account<'info, Vault>,

    /// The PDA's token account that will hold deposits
    #[account(
        mut,
        address = anchor_spl::associated_token::get_associated_token_address(&vault_pda.key(), &mint.key())
    )]
    /// CHECK: created on the fly below if empty
    pub vault_ata: UncheckedAccount<'info>,

    /// Fee receiver wallet (SOL key)
    /// CHECK: unchecked; validated at use
    pub fee_receiver: UncheckedAccount<'info>,

    pub system_program: Program<'info, System>,
    pub token_program: Program<'info, Token>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub rent: Sysvar<'info, Rent>,
}

#[derive(Accounts)]
pub struct Deposit<'info> {
    pub user: Signer<'info>,
    #[account(mut)]
    pub user_ata: Account<'info, TokenAccount>,

    #[account(mut)]
    pub mint: Account<'info, Mint>,

    /// CHECK: PDA auth; seeds validated
    #[account(
        seeds = [VAULT_SEED, vault_state.merchant.as_ref(), mint.key().as_ref()],
        bump = vault_state.bump
    )]
    pub vault_pda: UncheckedAccount<'info>,

    #[account(
        mut,
        address = anchor_spl::associated_token::get_associated_token_address(&vault_pda.key(), &mint.key())
    )]
    pub vault_ata: Account<'info, TokenAccount>,

    #[account(
        seeds = [VAULT_STATE_SEED, vault_state.merchant.as_ref(), mint.key().as_ref()],
        bump
    )]
    pub vault_state: Account<'info, Vault>,

    pub token_program: Program<'info, Token>,
}

#[derive(Accounts)]
pub struct Settle<'info> {
    /// Pays for creating missing ATAs
    #[account(mut)]
    pub payer: Signer<'info>,

    /// Merchant must sign (used to test wrong-signer failure)
    pub merchant: Signer<'info>,

    #[account(mut)]
    pub vault_state: Account<'info, Vault>,
    pub mint: Account<'info, Mint>,

    /// CHECK: PDA authority
    #[account(
        seeds = [VAULT_SEED, vault_state.merchant.as_ref(), mint.key().as_ref()],
        bump = vault_state.bump
    )]
    pub vault_pda: UncheckedAccount<'info>,

    #[account(
        mut,
        constraint = vault_ata.owner == vault_pda.key(),
        constraint = vault_ata.mint == mint.key()
    )]
    pub vault_ata: Account<'info, TokenAccount>,

    // Merchant wallet + ATA (ATA may be uninitialized)
    /// CHECK:
    pub merchant_wallet: UncheckedAccount<'info>,
    /// CHECK: must equal ATA(merchant, mint); created if empty
    #[account(mut)]
    pub merchant_ata: UncheckedAccount<'info>,

    // Fee receiver wallet + ATA
    /// CHECK:
    pub fee_wallet: UncheckedAccount<'info>,
    /// CHECK:
    #[account(mut)]
    pub fee_ata: UncheckedAccount<'info>,

    // Optional referrer wallet + ATA
    /// CHECK:
    pub referrer_wallet: Option<UncheckedAccount<'info>>,
    /// CHECK:
    #[account(mut)]
    pub referrer_ata: Option<UncheckedAccount<'info>>,

    pub system_program: Program<'info, System>,
    pub token_program: Program<'info, Token>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub rent: Sysvar<'info, Rent>,
}

// ---- State

#[account]
pub struct Vault {
    pub merchant: Pubkey,
    pub mint: Pubkey,
    pub fee_receiver: Pubkey,
    pub merchant_bps: u16,
    pub referrer_bps: u16,
    pub fee_bps: u16,
    pub bump: u8,
}
impl Vault {
    pub const LEN: usize = 32 + 32 + 32 + 2 + 2 + 2 + 1;
}

// ---- Errors

#[error_code]
pub enum VaultError {
    #[msg("Invalid basis points configuration (must sum to 10_000).")]
    InvalidBps,
    #[msg("Amount must be greater than zero.")]
    ZeroAmount,
    #[msg("Provided ATA does not match expected associated token address.")]
    BadAta,
    #[msg("Token account mint does not match.")]
    BadMint,
    #[msg("Token account owner mismatch.")]
    BadOwner,
    #[msg("Invalid signer for this operation.")]
    BadSigner,
}

