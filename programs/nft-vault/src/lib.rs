use anchor_lang::prelude::*;
use anchor_spl::token::{self, Mint, Token, TokenAccount, Transfer};
use anchor_spl::associated_token::AssociatedToken;

declare_id!("VauLTmNfTy7NzGEwFtdGq1gRNGNXBZ7WUqzA4sJhK5RR");

// ── Seeds ─────────────────────────────────────────────────────────────────────
pub const VAULT_CONFIG_SEED: &[u8] = b"vault_config";
pub const LOAN_SEED:         &[u8] = b"loan";
pub const NFT_CUSTODY_SEED:  &[u8] = b"nft_custody";
pub const TREASURY_SEED:     &[u8] = b"treasury";

// ── Constants ─────────────────────────────────────────────────────────────────
pub const MAX_LTV_BPS:          u16 = 7_000;  // 70% max LTV
pub const LIQUIDATION_LTV_BPS:  u16 = 8_500;  // 85% liquidation threshold
pub const ORIGINATION_FEE_BPS:  u16 = 100;    // 1% origination fee
pub const PRECISION:            u128 = 1_000_000_000_000; // 1e12
pub const SECONDS_PER_YEAR:     u64 = 365 * 24 * 3600;

#[program]
pub mod nft_vault {
    use super::*;

    /// Initialize the vault configuration
    pub fn initialize(
        ctx: Context<Initialize>,
        interest_rate_bps: u16, // annualized, e.g. 1000 = 10%
    ) -> Result<()> {
        let config = &mut ctx.accounts.vault_config;
        config.authority        = ctx.accounts.authority.key();
        config.treasury         = ctx.accounts.treasury.key();
        config.interest_rate_bps = interest_rate_bps;
        config.total_loans      = 0;
        config.total_outstanding = 0;
        config.paused           = false;
        config.bump             = ctx.bumps.vault_config;

        emit!(VaultInitialized {
            config: config.key(),
            interest_rate_bps,
        });

        Ok(())
    }

    /// Deposit an NFT as collateral and receive a SOL loan
    pub fn create_loan(
        ctx: Context<CreateLoan>,
        loan_amount: u64,   // lamports to borrow
        nft_value:   u64,   // oracle-provided NFT valuation in lamports
    ) -> Result<()> {
        require!(!ctx.accounts.vault_config.paused, VaultError::Paused);
        require!(loan_amount > 0, VaultError::ZeroAmount);

        // Validate LTV: loan_amount / nft_value <= MAX_LTV
        let ltv = (loan_amount as u128)
            .checked_mul(10_000)
            .ok_or(VaultError::MathOverflow)?
            .checked_div(nft_value as u128)
            .ok_or(VaultError::MathOverflow)? as u16;
        require!(ltv <= MAX_LTV_BPS, VaultError::LtvExceeded);

        // Collect origination fee
        let fee = (loan_amount as u128)
            .checked_mul(ORIGINATION_FEE_BPS as u128)
            .ok_or(VaultError::MathOverflow)?
            .checked_div(10_000)
            .ok_or(VaultError::MathOverflow)? as u64;

        // Transfer NFT from user to custody PDA
        let cpi_ctx = CpiContext::new(
            ctx.accounts.token_program.to_account_info(),
            Transfer {
                from:      ctx.accounts.user_nft_account.to_account_info(),
                to:        ctx.accounts.nft_custody.to_account_info(),
                authority: ctx.accounts.borrower.to_account_info(),
            },
        );
        token::transfer(cpi_ctx, 1)?; // NFTs have amount = 1

        // Record loan
        let loan = &mut ctx.accounts.loan;
        loan.borrower          = ctx.accounts.borrower.key();
        loan.nft_mint          = ctx.accounts.nft_mint.key();
        loan.principal         = loan_amount;
        loan.outstanding       = loan_amount;
        loan.nft_value         = nft_value;
        loan.interest_rate_bps = ctx.accounts.vault_config.interest_rate_bps;
        loan.originated_at     = Clock::get()?.unix_timestamp;
        loan.last_accrual      = Clock::get()?.unix_timestamp;
        loan.liquidated        = false;
        loan.bump              = ctx.bumps.loan;

        ctx.accounts.vault_config.total_loans      += 1;
        ctx.accounts.vault_config.total_outstanding += loan_amount;

        // Send lamports to borrower (minus fee to treasury)
        let net_amount = loan_amount - fee;
        **ctx.accounts.vault_config.to_account_info().try_borrow_mut_lamports()? -= loan_amount;
        **ctx.accounts.borrower.to_account_info().try_borrow_mut_lamports()? += net_amount;
        **ctx.accounts.treasury.to_account_info().try_borrow_mut_lamports()? += fee;

        emit!(LoanCreated {
            loan:      loan.key(),
            borrower:  loan.borrower,
            nft_mint:  loan.nft_mint,
            principal: loan_amount,
            ltv,
        });

        Ok(())
    }

    /// Accrue interest on a loan
    pub fn accrue_interest(ctx: Context<AccrueInterest>) -> Result<()> {
        let loan   = &mut ctx.accounts.loan;
        let config = &ctx.accounts.vault_config;
        let now    = Clock::get()?.unix_timestamp;

        let elapsed = (now - loan.last_accrual) as u64;
        if elapsed == 0 { return Ok(()); }

        // Simple interest: principal * rate * time / year
        let interest = (loan.outstanding as u128)
            .checked_mul(config.interest_rate_bps as u128)
            .ok_or(VaultError::MathOverflow)?
            .checked_mul(elapsed as u128)
            .ok_or(VaultError::MathOverflow)?
            .checked_div(10_000 * SECONDS_PER_YEAR as u128)
            .ok_or(VaultError::MathOverflow)? as u64;

        loan.outstanding      = loan.outstanding.checked_add(interest).ok_or(VaultError::MathOverflow)?;
        loan.last_accrual     = now;

        emit!(InterestAccrued {
            loan:     loan.key(),
            interest,
            outstanding: loan.outstanding,
        });

        Ok(())
    }

    /// Repay part or all of a loan and reclaim NFT on full repayment
    pub fn repay(ctx: Context<Repay>, amount: u64) -> Result<()> {
        // First accrue interest
        let now     = Clock::get()?.unix_timestamp;
        let elapsed = (now - ctx.accounts.loan.last_accrual) as u64;
        if elapsed > 0 {
            let rate = ctx.accounts.vault_config.interest_rate_bps as u128;
            let interest = (ctx.accounts.loan.outstanding as u128)
                .checked_mul(rate)
                .ok_or(VaultError::MathOverflow)?
                .checked_mul(elapsed as u128)
                .ok_or(VaultError::MathOverflow)?
                .checked_div(10_000 * SECONDS_PER_YEAR as u128)
                .ok_or(VaultError::MathOverflow)? as u64;
            ctx.accounts.loan.outstanding = ctx.accounts.loan.outstanding
                .checked_add(interest)
                .ok_or(VaultError::MathOverflow)?;
            ctx.accounts.loan.last_accrual = now;
        }

        require!(amount > 0, VaultError::ZeroAmount);
        let repay_amount = amount.min(ctx.accounts.loan.outstanding);

        // Transfer SOL from borrower to vault
        **ctx.accounts.borrower.to_account_info().try_borrow_mut_lamports()? -= repay_amount;
        **ctx.accounts.vault_config.to_account_info().try_borrow_mut_lamports()? += repay_amount;

        ctx.accounts.loan.outstanding -= repay_amount;
        ctx.accounts.vault_config.total_outstanding = ctx.accounts.vault_config
            .total_outstanding
            .saturating_sub(repay_amount);

        // If fully repaid, return NFT
        if ctx.accounts.loan.outstanding == 0 {
            let config_seeds: &[&[&[u8]]] = &[&[VAULT_CONFIG_SEED, &[ctx.accounts.vault_config.bump]]];
            let cpi_ctx = CpiContext::new_with_signer(
                ctx.accounts.token_program.to_account_info(),
                Transfer {
                    from:      ctx.accounts.nft_custody.to_account_info(),
                    to:        ctx.accounts.user_nft_account.to_account_info(),
                    authority: ctx.accounts.vault_config.to_account_info(),
                },
                config_seeds,
            );
            token::transfer(cpi_ctx, 1)?;

            emit!(LoanRepaid {
                loan:    ctx.accounts.loan.key(),
                borrower: ctx.accounts.borrower.key(),
            });
        } else {
            emit!(PartialRepayment {
                loan:        ctx.accounts.loan.key(),
                amount:      repay_amount,
                outstanding: ctx.accounts.loan.outstanding,
            });
        }

        Ok(())
    }

    /// Liquidate an undercollateralized loan — caller receives NFT at discount
    pub fn liquidate(ctx: Context<Liquidate>, current_nft_value: u64) -> Result<()> {
        let loan = &ctx.accounts.loan;
        require!(!loan.liquidated, VaultError::AlreadyLiquidated);

        // Check if LTV exceeds liquidation threshold
        let current_ltv = (loan.outstanding as u128)
            .checked_mul(10_000)
            .ok_or(VaultError::MathOverflow)?
            .checked_div(current_nft_value as u128)
            .ok_or(VaultError::MathOverflow)? as u16;

        require!(current_ltv >= LIQUIDATION_LTV_BPS, VaultError::NotLiquidatable);

        // Liquidator repays outstanding and receives NFT
        let repay_amount = loan.outstanding;
        **ctx.accounts.liquidator.to_account_info().try_borrow_mut_lamports()? -= repay_amount;
        **ctx.accounts.vault_config.to_account_info().try_borrow_mut_lamports()? += repay_amount;

        // Transfer NFT to liquidator
        let config_seeds: &[&[&[u8]]] = &[&[VAULT_CONFIG_SEED, &[ctx.accounts.vault_config.bump]]];
        let cpi_ctx = CpiContext::new_with_signer(
            ctx.accounts.token_program.to_account_info(),
            Transfer {
                from:      ctx.accounts.nft_custody.to_account_info(),
                to:        ctx.accounts.liquidator_nft_account.to_account_info(),
                authority: ctx.accounts.vault_config.to_account_info(),
            },
            config_seeds,
        );
        token::transfer(cpi_ctx, 1)?;

        ctx.accounts.loan.liquidated = true;
        ctx.accounts.vault_config.total_outstanding = ctx.accounts.vault_config
            .total_outstanding
            .saturating_sub(repay_amount);

        emit!(LoanLiquidated {
            loan:       ctx.accounts.loan.key(),
            liquidator: ctx.accounts.liquidator.key(),
            repay_amount,
            current_ltv,
        });

        Ok(())
    }

    /// Admin: update interest rate
    pub fn set_interest_rate(ctx: Context<AdminOnly>, new_rate: u16) -> Result<()> {
        ctx.accounts.vault_config.interest_rate_bps = new_rate;
        Ok(())
    }

    /// Admin: pause/unpause
    pub fn set_paused(ctx: Context<AdminOnly>, paused: bool) -> Result<()> {
        ctx.accounts.vault_config.paused = paused;
        Ok(())
    }
}

// ── Account structures ────────────────────────────────────────────────────────

#[account]
pub struct VaultConfig {
    pub authority:           Pubkey,
    pub treasury:            Pubkey,
    pub interest_rate_bps:   u16,
    pub total_loans:         u64,
    pub total_outstanding:   u64,
    pub paused:              bool,
    pub bump:                u8,
}

#[account]
pub struct Loan {
    pub borrower:            Pubkey,
    pub nft_mint:            Pubkey,
    pub principal:           u64,
    pub outstanding:         u64,
    pub nft_value:           u64,
    pub interest_rate_bps:   u16,
    pub originated_at:       i64,
    pub last_accrual:        i64,
    pub liquidated:          bool,
    pub bump:                u8,
}

// ── Instruction contexts ──────────────────────────────────────────────────────

#[derive(Accounts)]
pub struct Initialize<'info> {
    #[account(mut)]
    pub authority: Signer<'info>,

    #[account(
        init,
        payer = authority,
        space = 8 + 32 + 32 + 2 + 8 + 8 + 1 + 1,
        seeds = [VAULT_CONFIG_SEED],
        bump
    )]
    pub vault_config: Account<'info, VaultConfig>,

    /// CHECK: treasury is a SOL-receiving wallet
    #[account(mut, seeds = [TREASURY_SEED], bump)]
    pub treasury: AccountInfo<'info>,

    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct CreateLoan<'info> {
    #[account(mut)]
    pub borrower: Signer<'info>,

    #[account(mut, seeds = [VAULT_CONFIG_SEED], bump = vault_config.bump)]
    pub vault_config: Account<'info, VaultConfig>,

    #[account(
        init,
        payer = borrower,
        space = 8 + 32 + 32 + 8 + 8 + 8 + 2 + 8 + 8 + 1 + 1,
        seeds = [LOAN_SEED, borrower.key().as_ref(), nft_mint.key().as_ref()],
        bump
    )]
    pub loan: Account<'info, Loan>,

    pub nft_mint: Account<'info, Mint>,

    #[account(mut, token::mint = nft_mint, token::authority = borrower)]
    pub user_nft_account: Account<'info, TokenAccount>,

    #[account(
        init,
        payer = borrower,
        token::mint = nft_mint,
        token::authority = vault_config,
        seeds = [NFT_CUSTODY_SEED, nft_mint.key().as_ref()],
        bump
    )]
    pub nft_custody: Account<'info, TokenAccount>,

    /// CHECK: validated by seed
    #[account(mut, seeds = [TREASURY_SEED], bump)]
    pub treasury: AccountInfo<'info>,

    pub token_program:       Program<'info, Token>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program:      Program<'info, System>,
    pub rent:                Sysvar<'info, Rent>,
}

#[derive(Accounts)]
pub struct AccrueInterest<'info> {
    #[account(mut, seeds = [VAULT_CONFIG_SEED], bump = vault_config.bump)]
    pub vault_config: Account<'info, VaultConfig>,

    #[account(mut)]
    pub loan: Account<'info, Loan>,
}

#[derive(Accounts)]
pub struct Repay<'info> {
    #[account(mut)]
    pub borrower: Signer<'info>,

    #[account(mut, seeds = [VAULT_CONFIG_SEED], bump = vault_config.bump)]
    pub vault_config: Account<'info, VaultConfig>,

    #[account(mut, has_one = borrower)]
    pub loan: Account<'info, Loan>,

    #[account(mut, seeds = [NFT_CUSTODY_SEED, loan.nft_mint.as_ref()], bump)]
    pub nft_custody: Account<'info, TokenAccount>,

    #[account(mut, token::mint = loan.nft_mint, token::authority = borrower)]
    pub user_nft_account: Account<'info, TokenAccount>,

    pub token_program: Program<'info, Token>,
}

#[derive(Accounts)]
pub struct Liquidate<'info> {
    #[account(mut)]
    pub liquidator: Signer<'info>,

    #[account(mut, seeds = [VAULT_CONFIG_SEED], bump = vault_config.bump)]
    pub vault_config: Account<'info, VaultConfig>,

    #[account(mut)]
    pub loan: Account<'info, Loan>,

    #[account(mut, seeds = [NFT_CUSTODY_SEED, loan.nft_mint.as_ref()], bump)]
    pub nft_custody: Account<'info, TokenAccount>,

    #[account(mut, token::mint = loan.nft_mint, token::authority = liquidator)]
    pub liquidator_nft_account: Account<'info, TokenAccount>,

    pub token_program: Program<'info, Token>,
}

#[derive(Accounts)]
pub struct AdminOnly<'info> {
    pub authority: Signer<'info>,
    #[account(mut, has_one = authority, seeds = [VAULT_CONFIG_SEED], bump = vault_config.bump)]
    pub vault_config: Account<'info, VaultConfig>,
}

// ── Events ────────────────────────────────────────────────────────────────────

#[event] pub struct VaultInitialized { pub config: Pubkey, pub interest_rate_bps: u16 }
#[event] pub struct LoanCreated { pub loan: Pubkey, pub borrower: Pubkey, pub nft_mint: Pubkey, pub principal: u64, pub ltv: u16 }
#[event] pub struct InterestAccrued { pub loan: Pubkey, pub interest: u64, pub outstanding: u64 }
#[event] pub struct LoanRepaid { pub loan: Pubkey, pub borrower: Pubkey }
#[event] pub struct PartialRepayment { pub loan: Pubkey, pub amount: u64, pub outstanding: u64 }
#[event] pub struct LoanLiquidated { pub loan: Pubkey, pub liquidator: Pubkey, pub repay_amount: u64, pub current_ltv: u16 }

// ── Errors ────────────────────────────────────────────────────────────────────

#[error_code]
pub enum VaultError {
    #[msg("Vault is paused")]              Paused,
    #[msg("Amount must be > 0")]           ZeroAmount,
    #[msg("LTV exceeds maximum")]          LtvExceeded,
    #[msg("Math overflow")]                MathOverflow,
    #[msg("Loan not liquidatable yet")]    NotLiquidatable,
    #[msg("Loan already liquidated")]      AlreadyLiquidated,
}
