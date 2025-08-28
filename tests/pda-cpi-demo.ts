// import * as anchor from "@coral-xyz/anchor";
// import { Program } from "@coral-xyz/anchor";
// import { PdaCpiDemo } from "../target/types/pda_cpi_demo";

// describe("pda-cpi-demo", () => {
//   // Configure the client to use the local cluster.
//   anchor.setProvider(anchor.AnchorProvider.env());

//   const program = anchor.workspace.pdaCpiDemo as Program<PdaCpiDemo>;

//   it("Is initialized!", async () => {
//     // Add your test here.
//     const tx = await program.methods.initialize().rpc();
//     console.log("Your transaction signature", tx);
//   });
// });



import * as anchor from "@coral-xyz/anchor";
import { Program } from "@coral-xyz/anchor";
import { Keypair, PublicKey, SystemProgram } from "@solana/web3.js";
import {
  getAssociatedTokenAddressSync,
  TOKEN_PROGRAM_ID,
  createMint,
  mintTo,
  getAccount,
} from "@solana/spl-token";
import { PDACpiDemo } from "../target/types/pda_cpi_demo";

describe("pda_cpi_demo", () => {
 // Configure the client to use the local cluster.
  anchor.setProvider(anchor.AnchorProvider.env());

  const program = anchor.workspace.pdaCpiDemo as Program<PdaCpiDemo>;

  let mint: PublicKey;
  let merchant = Keypair.generate();
  let feeReceiver = Keypair.generate();
  let referrer = Keypair.generate();
  let user = Keypair.generate();

  let vaultPda: PublicKey;
  let vaultStatePda: PublicKey;
  let vaultAta: PublicKey;

  const MERCHANT_BPS = 9600;
  const REFERRER_BPS = 200;
  const FEE_BPS = 200;

  it("Airdrop SOL to test keypairs", async () => {
    for (const kp of [merchant, feeReceiver, referrer, user]) {
      await provider.connection.confirmTransaction(
        await provider.connection.requestAirdrop(kp.publicKey, 2e9),
        "confirmed"
      );
    }
  });

  it("Creates mint + mints user funds", async () => {
    mint = await createMint(
      provider.connection,
      user,            // payer
      user.publicKey,  // mint authority
      null,            // freeze authority
      6                // decimals
    );

    const userAta = getAssociatedTokenAddressSync(mint, user.publicKey);
    // create & mint user 1,000 tokens (1_000_000000 with 6 decimals)
    await mintTo(
      provider.connection,
      user,
      mint,
      userAta,
      user.publicKey,
      1_000_000_000n
    );
  });

  it("Initializes vault", async () => {
    // PDAs
    [vaultPda] = PublicKey.findProgramAddressSync(
      [Buffer.from("vault"), merchant.publicKey.toBuffer(), mint.toBuffer()],
      program.programId
    );
    [vaultStatePda] = PublicKey.findProgramAddressSync(
      [Buffer.from("vault_state"), merchant.publicKey.toBuffer(), mint.toBuffer()],
      program.programId
    );
    vaultAta = getAssociatedTokenAddressSync(mint, vaultPda, true);

    await program.methods
      .initializeVault(MERCHANT_BPS, REFERRER_BPS, FEE_BPS)
      .accounts({
        payer: provider.wallet.publicKey,
        merchant: merchant.publicKey,
        mint,
        vaultPda,
        vaultState: vaultStatePda,
        vaultAta,
        feeReceiver: feeReceiver.publicKey,
        systemProgram: SystemProgram.programId,
        tokenProgram: TOKEN_PROGRAM_ID,
        associatedTokenProgram: anchor.utils.token.ASSOCIATED_PROGRAM_ID,
        rent: anchor.web3.SYSVAR_RENT_PUBKEY,
      })
      .signers([merchant])
      .rpc();

    // The vault ATA may have been just created; check it exists
    const ataAcc = await getAccount(provider.connection, vaultAta);
    expect(ataAcc.amount).toEqual(0n);
  });

  it("Deposit increases vault balance", async () => {
    const userAta = getAssociatedTokenAddressSync(mint, user.publicKey);
    const before = (await getAccount(provider.connection, vaultAta)).amount;

    await program.methods
      .deposit(new anchor.BN(250_000_000)) // 250 tokens (6 decimals)
      .accounts({
        user: user.publicKey,
        userAta,
        mint,
        vaultPda,
        vaultAta,
        vaultState: vaultStatePda,
        tokenProgram: TOKEN_PROGRAM_ID,
      })
      .signers([user])
      .rpc();

    const after = (await getAccount(provider.connection, vaultAta)).amount;
    expect(after - before).toEqual(250_000_000n);
  });

  it("Settlement splits correctly WITH referrer", async () => {
    const payer = provider.wallet as anchor.Wallet;

    const merchantAta = getAssociatedTokenAddressSync(mint, merchant.publicKey);
    const feeAta = getAssociatedTokenAddressSync(mint, feeReceiver.publicKey);
    const referrerAta = getAssociatedTokenAddressSync(mint, referrer.publicKey);

    const amount = 100_000_000n; // 100 tokens

    // Pre balances
    const vBefore = (await getAccount(provider.connection, vaultAta)).amount;
    const mBefore = (await safeGetAmount(merchantAta));
    const rBefore = (await safeGetAmount(referrerAta));
    const fBefore = (await safeGetAmount(feeAta));

    await program.methods
      .settle(new anchor.BN(amount))
      .accounts({
        payer: payer.publicKey,
        merchant: merchant.publicKey,
        vaultState: vaultStatePda,
        mint,
        vaultPda,
        vaultAta,
        merchantWallet: merchant.publicKey,
        merchantAta,
        feeWallet: feeReceiver.publicKey,
        feeAta,
        referrerWallet: referrer.publicKey,
        referrerAta,
        systemProgram: SystemProgram.programId,
        tokenProgram: TOKEN_PROGRAM_ID,
        associatedTokenProgram: anchor.utils.token.ASSOCIATED_PROGRAM_ID,
        rent: anchor.web3.SYSVAR_RENT_PUBKEY,
      })
      .signers([merchant])
      .rpc();

    // Expected splits: 96 merchant, 2 referrer, 2 fee (with 6 decimals)
    const mDelta = (await safeGetAmount(merchantAta)) - mBefore;
    const rDelta = (await safeGetAmount(referrerAta)) - rBefore;
    const fDelta = (await safeGetAmount(feeAta)) - fBefore;
    const vDelta = vBefore - (await getAccount(provider.connection, vaultAta)).amount;

    expect(mDelta).toEqual(96_000_000n + 0n); // 96
    expect(rDelta).toEqual(2_000_000n); // 2
    expect(fDelta).toEqual(2_000_000n); // 2
    expect(vDelta).toEqual(100_000_000n);
  });

  it("Settlement splits correctly WITHOUT referrer (ref bps rolls into merchant)", async () => {
    const payer = provider.wallet as anchor.Wallet;

    const merchantAta = getAssociatedTokenAddressSync(mint, merchant.publicKey);
    const feeAta = getAssociatedTokenAddressSync(mint, feeReceiver.publicKey);

    const amount = 50_000_000n; // 50 tokens

    const mBefore = (await safeGetAmount(merchantAta));
    const fBefore = (await safeGetAmount(feeAta));

    await program.methods
      .settle(new anchor.BN(amount))
      .accounts({
        payer: payer.publicKey,
        merchant: merchant.publicKey,
        vaultState: vaultStatePda,
        mint,
        vaultPda,
        vaultAta,
        merchantWallet: merchant.publicKey,
        merchantAta,
        feeWallet: feeReceiver.publicKey,
        feeAta,
        referrerWallet: null,
        referrerAta: null,
        systemProgram: SystemProgram.programId,
        tokenProgram: TOKEN_PROGRAM_ID,
        associatedTokenProgram: anchor.utils.token.ASSOCIATED_PROGRAM_ID,
        rent: anchor.web3.SYSVAR_RENT_PUBKEY,
      })
      .signers([merchant])
      .rpc();

    // Expected: merchant 98% (96 + 2 rolled over), fee 2%
    const mDelta = (await safeGetAmount(merchantAta)) - mBefore;
    const fDelta = (await safeGetAmount(feeAta)) - fBefore;
    expect(mDelta).toEqual(49_000_000n); // 49
    expect(fDelta).toEqual(1_000_000n);  // 1
  });

  it("Fails: wrong signer (someone else tries to settle)", async () => {
    const payer = provider.wallet as anchor.Wallet;
    const merchantAta = getAssociatedTokenAddressSync(mint, merchant.publicKey);
    const feeAta = getAssociatedTokenAddressSync(mint, feeReceiver.publicKey);

    // try to settle with `user` as signer instead of `merchant`
    await expect(
      program.methods
        .settle(new anchor.BN(10_000_000)) // 10
        .accounts({
          payer: payer.publicKey,
          merchant: user.publicKey, // WRONG SIGNER
          vaultState: vaultStatePda,
          mint,
          vaultPda,
          vaultAta,
          merchantWallet: merchant.publicKey,
          merchantAta,
          feeWallet: feeReceiver.publicKey,
          feeAta,
          referrerWallet: null,
          referrerAta: null,
          systemProgram: SystemProgram.programId,
          tokenProgram: TOKEN_PROGRAM_ID,
          associatedTokenProgram: anchor.utils.token.ASSOCIATED_PROGRAM_ID,
          rent: anchor.web3.SYSVAR_RENT_PUBKEY,
        })
        .signers([user]) // user signs, not merchant
        .rpc()
    ).rejects.toThrow();
  });

  it("Fails: wrong PDA seeds provided", async () => {
    const payer = provider.wallet as anchor.Wallet;
    const merchantAta = getAssociatedTokenAddressSync(mint, merchant.publicKey);
    const feeAta = getAssociatedTokenAddressSync(mint, feeReceiver.publicKey);

    // fabricate a bad PDA (by using a different seed owner)
    const fakeOwner = Keypair.generate().publicKey;
    const [badVaultPda] = PublicKey.findProgramAddressSync(
      [Buffer.from("vault"), fakeOwner.toBuffer(), mint.toBuffer()],
      program.programId
    );
    const badVaultAta = getAssociatedTokenAddressSync(mint, badVaultPda, true);

    await expect(
      program.methods
        .settle(new anchor.BN(5_000_000)) // 5
        .accounts({
          payer: payer.publicKey,
          merchant: merchant.publicKey,
          vaultState: vaultStatePda,
          mint,
          vaultPda: badVaultPda,       // WRONG PDA
          vaultAta: badVaultAta,       // ATA won't match constraints
          merchantWallet: merchant.publicKey,
          merchantAta,
          feeWallet: feeReceiver.publicKey,
          feeAta,
          referrerWallet: null,
          referrerAta: null,
          systemProgram: SystemProgram.programId,
          tokenProgram: TOKEN_PROGRAM_ID,
          associatedTokenProgram: anchor.utils.token.ASSOCIATED_PROGRAM_ID,
          rent: anchor.web3.SYSVAR_RENT_PUBKEY,
        })
        .signers([merchant])
        .rpc()
    ).rejects.toThrow();
  });

  // ---- helpers
  async function safeGetAmount(ata: PublicKey): Promise<bigint> {
    try {
      const acc = await getAccount(provider.connection, ata);
      return acc.amount;
    } catch {
      return 0n;
    }
  }
});
