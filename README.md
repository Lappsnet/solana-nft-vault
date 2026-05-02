# Solana NFT Vault — Collateralized NFT Lending

An Anchor program on **Solana** that allows NFT holders to use their NFTs as collateral to borrow SOL. Inspired by NFTfi / Blur Blend, built natively on Solana.

## How It Works

```
Borrower ──► deposit NFT ──► [Custody PDA] ──► receive SOL loan
                │
                ├── accrue_interest() ← called periodically
                ├── repay()           ← partial or full, get NFT back
                └── liquidate()       ← if LTV > 85%, anyone can liquidate
```

## Key Parameters

| Parameter | Value |
|---|---|
| Max LTV | 70% |
| Liquidation threshold | 85% |
| Origination fee | 1% |
| Interest model | Simple annualized (BPS) |

## Security Model

- NFTs held in **PDA-controlled custody accounts** — admin cannot steal
- `has_one` constraints verify borrower ownership of loans
- LTV check at origination — prevents undercollateralized loans
- Liquidation is permissionless — anyone can trigger if LTV breached
- Emergency pause by authority

## Program Instructions

| Instruction | Description |
|---|---|
| `initialize` | Set up vault config and treasury |
| `create_loan` | Deposit NFT, receive SOL (up to 70% LTV) |
| `accrue_interest` | Update outstanding balance |
| `repay` | Repay SOL, receive NFT back on full repayment |
| `liquidate` | Repay for undercollateralized loan, receive NFT |
| `set_interest_rate` | Admin: update APR |
| `set_paused` | Admin: pause new loans |

## Quick Start

```bash
yarn install
anchor build
anchor test
```

## Deploy

```bash
solana config set --url devnet
anchor deploy --provider.cluster devnet
anchor idl init --filepath target/idl/nft_vault.json <PROGRAM_ID>
```

## License

MIT
