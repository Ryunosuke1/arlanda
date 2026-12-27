//! Solana transaction encoding for the adapter's legs: PDA derivation,
//! legacy-transaction serialization, compute-budget instructions, and the
//! per-venue swap instruction builders (Orca Whirlpool `swap`, Raydium CPMM
//! `swap_base_input`, Raydium CLMM `swap`, SPL stake-pool `DepositSol`).
//!
//! Constraints modelled explicitly (design 2026-12-23):
//! - **1232-byte tx cap** (legacy/v0 wire limit): [`build_legacy_tx`]
//!   rejects oversize transactions instead of emitting an unsendable one.
//!   A multi-leg cycle without an on-chain router program spends ~32 bytes
//!   per distinct account plus per-leg instruction data, which bounds
//!   practical cycle length well below the EVM router case.
//! - **Compute units**: every built tx carries `SetComputeUnitLimit` (and
//!   optionally `SetComputeUnitPrice`); the fee estimate is
//!   `5000 lamports/signature + CU_limit × CU_price / 1e6`. Simulation
//!   reports `unitsConsumed` to size the limit from.
//! - **No flash, own capital**: legs are pre-sized from quotes
//!   ([`build_cycle_tx`] chains quote outputs as next-leg inputs with a
//!   slippage floor per leg). Without a router program there is no
//!   balance-delta chaining on-chain, so a leg whose actual output lands
//!   below the pre-sized next input fails the whole tx — the slippage
//!   floor is what makes that failure atomic instead of lossy.
//!
//! Nothing here signs or broadcasts. Built transactions carry a zero
//! signature placeholder and are meant for `simulateTransaction`
//! (`sigVerify: false`).

use crate::errors::ArlandaError;
use crate::token_id::parse_pubkey;

use super::pool::{SolanaPool, SolanaVenue};

/// Legacy/v0 transaction wire-size cap.
pub const MAX_TX_BYTES: usize = 1232;
/// Base fee per signature, lamports.
pub const LAMPORTS_PER_SIGNATURE: u64 = 5_000;
/// Default compute-unit limit for a single swap leg (simulation refines it).
pub const DEFAULT_CU_LIMIT: u32 = 400_000;

pub fn pubkey(s: &str) -> [u8; 32] {
    parse_pubkey(s).expect("hardcoded pubkey must parse")
}

pub mod programs {
    use super::pubkey;
    pub fn system() -> [u8; 32] {
        [0u8; 32]
    }
    pub fn token() -> [u8; 32] {
        pubkey("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA")
    }
    pub fn token_2022() -> [u8; 32] {
        pubkey("TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb")
    }
    pub fn associated_token() -> [u8; 32] {
        pubkey("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL")
    }
    pub fn compute_budget() -> [u8; 32] {
        pubkey("ComputeBudget111111111111111111111111111111")
    }
    pub fn orca_whirlpool() -> [u8; 32] {
        pubkey("whirLbMiicVdio4qvUfM5KAg6Ct8VwpYzGff3uctyCc")
    }
    pub fn raydium_clmm() -> [u8; 32] {
        pubkey("CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK")
    }
    pub fn raydium_cpmm() -> [u8; 32] {
        pubkey("CPMMoo8L3F4NbTegBCKVNunggL7H1ZpdTHKxQB5qKP1C")
    }
    pub fn raydium_amm_v4() -> [u8; 32] {
        pubkey("675kPX9MHTjS2zt1qfr1NYHuzeLXfQM9H24wFSUt1Mp8")
    }
    pub fn stake_pool() -> [u8; 32] {
        pubkey("SPoo1Ku8WFXoNDMHPsrGSTSG1Y47rzgn41SLUNakuHy")
    }
}

// ── SHA-256 (PDA derivation + Anchor discriminators) ────────────────────────

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let bit_len = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for block in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([block[4 * i], block[4 * i + 1], block[4 * i + 2], block[4 * i + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
            (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (hi, v) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *hi = hi.wrapping_add(v);
        }
    }
    let mut out = [0u8; 32];
    for (i, v) in h.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&v.to_be_bytes());
    }
    out
}

/// Anchor instruction discriminator: first 8 bytes of sha256("global:<name>").
pub fn anchor_discriminator(name: &str) -> [u8; 8] {
    let hash = sha256(format!("global:{name}").as_bytes());
    hash[..8].try_into().unwrap()
}

// ── ed25519 on-curve check (PDA validity) ───────────────────────────────────
// Field arithmetic mod p = 2^255 - 19 on [u64; 4] little-endian limbs.
// Only what PDA derivation needs: mulmod, powmod, and the curve equation
// -x^2 + y^2 = 1 + d x^2 y^2  <=>  x^2 = (y^2 - 1) / (d y^2 + 1).

type Fe = [u64; 4];

fn fe_from_bytes(b: &[u8; 32]) -> Fe {
    let mut out = [0u64; 4];
    for i in 0..4 {
        out[i] = u64::from_le_bytes(b[8 * i..8 * i + 8].try_into().unwrap());
    }
    out
}

fn fe_is_zero(a: &Fe) -> bool {
    a.iter().all(|&x| x == 0)
}

/// a >= p ?
fn fe_ge_p(a: &Fe) -> bool {
    // p = 2^255 - 19 = 0x7fff...ffed
    const P: Fe = [0xffff_ffff_ffff_ffed, 0xffff_ffff_ffff_ffff, 0xffff_ffff_ffff_ffff, 0x7fff_ffff_ffff_ffff];
    for i in (0..4).rev() {
        if a[i] != P[i] {
            return a[i] > P[i];
        }
    }
    true
}

fn fe_add(a: &Fe, b: &Fe) -> Fe {
    let mut out = [0u64; 4];
    let mut carry = 0u128;
    for i in 0..4 {
        let v = a[i] as u128 + b[i] as u128 + carry;
        out[i] = v as u64;
        carry = v >> 64;
    }
    // Reduce mod p: if >= p (or overflowed past 2^256), subtract p.
    // carry here means value >= 2^256 > p; adding 38 (= 2*19) mod p handles
    // the 2^256 ≡ 38 (mod p) wrap before the conditional subtract.
    if carry > 0 {
        let mut c = 38u128;
        for limb in out.iter_mut() {
            let v = *limb as u128 + c;
            *limb = v as u64;
            c = v >> 64;
        }
    }
    if fe_ge_p(&out) {
        out = fe_sub_p(&out);
    }
    out
}

fn fe_sub_p(a: &Fe) -> Fe {
    const P: Fe = [0xffff_ffff_ffff_ffed, 0xffff_ffff_ffff_ffff, 0xffff_ffff_ffff_ffff, 0x7fff_ffff_ffff_ffff];
    let mut out = [0u64; 4];
    let mut borrow = 0i128;
    for i in 0..4 {
        let v = a[i] as i128 - P[i] as i128 - borrow;
        if v < 0 {
            out[i] = (v + (1i128 << 64)) as u64;
            borrow = 1;
        } else {
            out[i] = v as u64;
            borrow = 0;
        }
    }
    out
}

fn fe_sub(a: &Fe, b: &Fe) -> Fe {
    // a - b mod p, assuming a, b < p: add 2p first via fe_add(a, p - b) is
    // messy; do direct borrow then add p if underflowed.
    let mut out = [0u64; 4];
    let mut borrow = 0i128;
    for i in 0..4 {
        let v = a[i] as i128 - b[i] as i128 - borrow;
        if v < 0 {
            out[i] = (v + (1i128 << 64)) as u64;
            borrow = 1;
        } else {
            out[i] = v as u64;
            borrow = 0;
        }
    }
    if borrow > 0 {
        const P: Fe = [0xffff_ffff_ffff_ffed, 0xffff_ffff_ffff_ffff, 0xffff_ffff_ffff_ffff, 0x7fff_ffff_ffff_ffff];
        let mut carry = 0u128;
        for i in 0..4 {
            let v = out[i] as u128 + P[i] as u128 + carry;
            out[i] = v as u64;
            carry = v >> 64;
        }
    }
    out
}

fn fe_mul(a: &Fe, b: &Fe) -> Fe {
    // Schoolbook to 8 limbs, then pseudo-Mersenne reduction:
    // value = lo + hi*2^255 ≡ lo + hi*19 (mod p), applied until < 2^255.
    let mut wide = [0u64; 8];
    for i in 0..4 {
        let mut carry = 0u128;
        for j in 0..4 {
            let v = wide[i + j] as u128 + a[i] as u128 * b[j] as u128 + carry;
            wide[i + j] = v as u64;
            carry = v >> 64;
        }
        let mut k = i + 4;
        while carry > 0 && k < 8 {
            let v = wide[k] as u128 + carry;
            wide[k] = v as u64;
            carry = v >> 64;
            k += 1;
        }
    }
    // hi = wide >> 255 (bits 255..512), lo = wide & (2^255 - 1).
    let mut hi = [0u64; 5];
    for i in 0..5 {
        let lo_part = if i + 3 < 8 { wide[i + 3] >> 63 } else { 0 };
        let hi_part = if i + 4 < 8 { wide[i + 4] << 1 } else { 0 };
        hi[i] = lo_part | hi_part;
    }
    let mut lo: Fe = [wide[0], wide[1], wide[2], wide[3] & 0x7fff_ffff_ffff_ffff];
    // lo += hi * 19 (hi < 2^257, product < 2^262: fold the top limb too).
    let mut carry = 0u128;
    let mut acc = [0u64; 5];
    for i in 0..5 {
        let v = hi[i] as u128 * 19 + carry;
        acc[i] = v as u64;
        carry = v >> 64;
    }
    // acc[4] holds bits >= 256 of hi*19; 2^256 ≡ 38, and acc[4] is tiny.
    let top = acc[4] as u128 * 38;
    let mut c = top;
    for i in 0..4 {
        let v = lo[i] as u128 + acc[i] as u128 + c;
        lo[i] = v as u64;
        c = v >> 64;
    }
    if c > 0 {
        // Overflowed 2^256 once more: += 38.
        let mut cc = 38u128;
        for limb in lo.iter_mut() {
            let v = *limb as u128 + cc;
            *limb = v as u64;
            cc = v >> 64;
        }
    }
    // lo may still be >= p (but < 2^256); conditional subtract twice max.
    if fe_ge_p(&lo) {
        lo = fe_sub_p(&lo);
        if fe_ge_p(&lo) {
            lo = fe_sub_p(&lo);
        }
    }
    lo
}

fn fe_pow(a: &Fe, exp: &Fe) -> Fe {
    let mut result: Fe = [1, 0, 0, 0];
    let mut base = *a;
    for i in 0..256 {
        if (exp[i / 64] >> (i % 64)) & 1 == 1 {
            result = fe_mul(&result, &base);
        }
        if i != 255 {
            base = fe_mul(&base, &base);
        }
    }
    result
}

fn fe_inv(a: &Fe) -> Fe {
    // a^(p-2); p-2 = 2^255 - 21.
    const P_MINUS_2: Fe = [0xffff_ffff_ffff_ffeb, 0xffff_ffff_ffff_ffff, 0xffff_ffff_ffff_ffff, 0x7fff_ffff_ffff_ffff];
    fe_pow(a, &P_MINUS_2)
}

/// Is this 32-byte compressed ed25519 point on the curve?
/// A PDA must NOT be: `find_program_address` searches for a bump whose hash
/// lands off-curve, so no private key can exist for it.
pub fn is_on_curve(bytes: &[u8; 32]) -> bool {
    let sign = bytes[31] >> 7;
    let mut y_bytes = *bytes;
    y_bytes[31] &= 0x7f;
    let y = fe_from_bytes(&y_bytes);
    if fe_ge_p(&y) {
        return false; // non-canonical y
    }
    // d = -121665 / 121666 mod p, computed rather than hardcoding the
    // 255-bit constant.
    let d = {
        let num = fe_sub(&[0, 0, 0, 0], &[121665, 0, 0, 0]);
        fe_mul(&num, &fe_inv(&[121666, 0, 0, 0]))
    };
    let y2 = fe_mul(&y, &y);
    let u = fe_sub(&y2, &[1, 0, 0, 0]); // y^2 - 1
    let v = fe_add(&fe_mul(&d, &y2), &[1, 0, 0, 0]); // d y^2 + 1
    if fe_is_zero(&v) {
        return false;
    }
    let x2 = fe_mul(&u, &fe_inv(&v));
    if fe_is_zero(&x2) {
        return sign == 0; // x = 0 with sign bit set is invalid
    }
    // Legendre symbol x2^((p-1)/2) == 1 iff x2 is a quadratic residue.
    const P_MINUS_1_HALF: Fe =
        [0xffff_ffff_ffff_fff6, 0xffff_ffff_ffff_ffff, 0xffff_ffff_ffff_ffff, 0x3fff_ffff_ffff_ffff];
    fe_pow(&x2, &P_MINUS_1_HALF) == [1, 0, 0, 0]
}

/// `find_program_address`: try bump 255..=0, hash
/// `seeds || bump || program_id || "ProgramDerivedAddress"`, return the
/// first off-curve result.
pub fn find_program_address(seeds: &[&[u8]], program_id: &[u8; 32]) -> Option<([u8; 32], u8)> {
    for bump in (0..=255u8).rev() {
        let mut buf = Vec::new();
        for s in seeds {
            if s.len() > 32 {
                return None;
            }
            buf.extend_from_slice(s);
        }
        buf.push(bump);
        buf.extend_from_slice(program_id);
        buf.extend_from_slice(b"ProgramDerivedAddress");
        let hash = sha256(&buf);
        if !is_on_curve(&hash) {
            return Some((hash, bump));
        }
    }
    None
}

/// Associated token account for (owner, token_program, mint).
pub fn associated_token_address(owner: &[u8; 32], token_program: &[u8; 32], mint: &[u8; 32]) -> [u8; 32] {
    find_program_address(&[owner, token_program, mint], &programs::associated_token())
        .expect("ATA PDA always exists")
        .0
}

// ── instructions & legacy tx serialization ──────────────────────────────────

#[derive(Debug, Clone)]
pub struct AccountMeta {
    pub pubkey: [u8; 32],
    pub is_signer: bool,
    pub is_writable: bool,
}

impl AccountMeta {
    pub fn signer_writable(pubkey: [u8; 32]) -> Self {
        Self { pubkey, is_signer: true, is_writable: true }
    }
    pub fn writable(pubkey: [u8; 32]) -> Self {
        Self { pubkey, is_signer: false, is_writable: true }
    }
    pub fn readonly(pubkey: [u8; 32]) -> Self {
        Self { pubkey, is_signer: false, is_writable: false }
    }
}

#[derive(Debug, Clone)]
pub struct Instruction {
    pub program_id: [u8; 32],
    pub accounts: Vec<AccountMeta>,
    pub data: Vec<u8>,
}

fn compact_u16(out: &mut Vec<u8>, mut n: usize) {
    loop {
        let mut byte = (n & 0x7f) as u8;
        n >>= 7;
        if n > 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if n == 0 {
            break;
        }
    }
}

/// Serialize a legacy transaction with a zero signature placeholder for the
/// single fee payer. Account keys are ordered signer-writable,
/// signer-readonly, non-signer-writable, non-signer-readonly (first
/// appearance within each class), per the wire format. Rejects >1232 bytes.
pub fn build_legacy_tx(
    payer: &[u8; 32],
    instructions: &[Instruction],
    recent_blockhash: &[u8; 32],
) -> Result<Vec<u8>, ArlandaError> {
    // Collect account metas, merging flags (signer/writable win).
    let mut metas: Vec<AccountMeta> = vec![AccountMeta::signer_writable(*payer)];
    let add = |metas: &mut Vec<AccountMeta>, m: &AccountMeta| {
        if let Some(existing) = metas.iter_mut().find(|e| e.pubkey == m.pubkey) {
            existing.is_signer |= m.is_signer;
            existing.is_writable |= m.is_writable;
        } else {
            metas.push(m.clone());
        }
    };
    for ix in instructions {
        for m in &ix.accounts {
            add(&mut metas, m);
        }
        add(&mut metas, &AccountMeta::readonly(ix.program_id));
    }
    let class = |m: &AccountMeta| match (m.is_signer, m.is_writable) {
        (true, true) => 0,
        (true, false) => 1,
        (false, true) => 2,
        (false, false) => 3,
    };
    let mut ordered = metas.clone();
    ordered.sort_by_key(class); // stable: first appearance within class
    let index_of = |pk: &[u8; 32]| ordered.iter().position(|m| &m.pubkey == pk).unwrap() as u8;
    let num_signers = ordered.iter().filter(|m| m.is_signer).count();
    let num_readonly_signed = ordered.iter().filter(|m| m.is_signer && !m.is_writable).count();
    let num_readonly_unsigned = ordered.iter().filter(|m| !m.is_signer && !m.is_writable).count();

    let mut tx = Vec::new();
    compact_u16(&mut tx, num_signers);
    tx.extend(std::iter::repeat_n(0u8, 64 * num_signers)); // signature placeholders
    tx.push(num_signers as u8);
    tx.push(num_readonly_signed as u8);
    tx.push(num_readonly_unsigned as u8);
    compact_u16(&mut tx, ordered.len());
    for m in &ordered {
        tx.extend_from_slice(&m.pubkey);
    }
    tx.extend_from_slice(recent_blockhash);
    compact_u16(&mut tx, instructions.len());
    for ix in instructions {
        tx.push(index_of(&ix.program_id));
        compact_u16(&mut tx, ix.accounts.len());
        for m in &ix.accounts {
            tx.push(index_of(&m.pubkey));
        }
        compact_u16(&mut tx, ix.data.len());
        tx.extend_from_slice(&ix.data);
    }
    if tx.len() > MAX_TX_BYTES {
        return Err(ArlandaError::Internal(format!(
            "solana tx {} bytes exceeds {MAX_TX_BYTES}-byte cap ({} accounts, {} instructions)",
            tx.len(),
            ordered.len(),
            instructions.len()
        )));
    }
    Ok(tx)
}

pub fn set_compute_unit_limit_ix(units: u32) -> Instruction {
    let mut data = vec![2u8];
    data.extend_from_slice(&units.to_le_bytes());
    Instruction { program_id: programs::compute_budget(), accounts: vec![], data }
}

pub fn set_compute_unit_price_ix(micro_lamports: u64) -> Instruction {
    let mut data = vec![3u8];
    data.extend_from_slice(&micro_lamports.to_le_bytes());
    Instruction { program_id: programs::compute_budget(), accounts: vec![], data }
}

/// Estimated tx fee: base signature fee + priority fee
/// (`CU_limit × CU_price_micro / 1e6`, rounded up).
pub fn estimate_fee_lamports(cu_limit: u32, cu_price_micro_lamports: u64) -> u64 {
    LAMPORTS_PER_SIGNATURE
        + (cu_limit as u128 * cu_price_micro_lamports as u128).div_ceil(1_000_000) as u64
}

/// System program transfer (for wrapping SOL into a wSOL ATA).
pub fn system_transfer_ix(from: &[u8; 32], to: &[u8; 32], lamports: u64) -> Instruction {
    let mut data = Vec::with_capacity(12);
    data.extend_from_slice(&2u32.to_le_bytes()); // Transfer variant
    data.extend_from_slice(&lamports.to_le_bytes());
    Instruction {
        program_id: programs::system(),
        accounts: vec![AccountMeta::signer_writable(*from), AccountMeta::writable(*to)],
        data,
    }
}

/// SPL Token SyncNative (instruction 17): re-reads the wSOL account's
/// lamport balance as its token amount after a system transfer wrap.
pub fn sync_native_ix(wsol_account: &[u8; 32]) -> Instruction {
    Instruction {
        program_id: programs::token(),
        accounts: vec![AccountMeta::writable(*wsol_account)],
        data: vec![17u8],
    }
}

/// Create-idempotent associated token account instruction.
pub fn create_ata_idempotent_ix(
    payer: &[u8; 32],
    owner: &[u8; 32],
    mint: &[u8; 32],
    token_program: &[u8; 32],
) -> Instruction {
    let ata = associated_token_address(owner, token_program, mint);
    Instruction {
        program_id: programs::associated_token(),
        accounts: vec![
            AccountMeta::signer_writable(*payer),
            AccountMeta::writable(ata),
            AccountMeta::readonly(*owner),
            AccountMeta::readonly(*mint),
            AccountMeta::readonly(programs::system()),
            AccountMeta::readonly(*token_program),
        ],
        data: vec![1u8], // CreateIdempotent
    }
}

// ── venue swap instructions ─────────────────────────────────────────────────

/// Whirlpool sqrt-price bounds (Q64.64), tick range ±443636.
pub const WHIRLPOOL_MIN_SQRT_PRICE_X64: u128 = 4_295_048_016;
pub const WHIRLPOOL_MAX_SQRT_PRICE_X64: u128 = 79_226_673_515_401_279_992_447_579_055;

fn tick_array_start(tick: i32, spacing: u16) -> i32 {
    let size = spacing as i32 * 88;
    tick.div_euclid(size) * size
}

/// Orca Whirlpool `swap` (v1) instruction. `a_to_b` selects direction;
/// tick arrays are the current array plus the next two in swap direction.
/// Requires the pool's on-chain state (vaults, tick spacing/current).
pub fn orca_swap_ix(
    pool: &SolanaPool,
    authority: &[u8; 32],
    token_account_a: &[u8; 32],
    token_account_b: &[u8; 32],
    amount_in: u64,
    min_amount_out: u64,
    a_to_b: bool,
) -> Result<Instruction, ArlandaError> {
    let (vault_a, vault_b, spacing, tick) = match (pool.vault_a, pool.vault_b, pool.tick_spacing, pool.tick_current) {
        (Some(a), Some(b), Some(s), Some(t)) => (a, b, s, t),
        _ => return Err(ArlandaError::Internal("orca swap: pool missing on-chain state".into())),
    };
    let program = programs::orca_whirlpool();
    let start = tick_array_start(tick, spacing);
    let size = spacing as i32 * 88;
    let starts: [i32; 3] = if a_to_b {
        [start, start - size, start - 2 * size]
    } else {
        [start, start + size, start + 2 * size]
    };
    let mut accounts = vec![
        AccountMeta::readonly(programs::token()),
        AccountMeta::signer_writable(*authority),
        AccountMeta::writable(pool.id),
        AccountMeta::writable(*token_account_a),
        AccountMeta::writable(vault_a),
        AccountMeta::writable(*token_account_b),
        AccountMeta::writable(vault_b),
    ];
    for s in starts {
        let (pda, _) = find_program_address(
            &[b"tick_array", &pool.id, s.to_string().as_bytes()],
            &program,
        )
        .ok_or_else(|| ArlandaError::Internal("orca tick array PDA".into()))?;
        accounts.push(AccountMeta::writable(pda));
    }
    let (oracle, _) = find_program_address(&[b"oracle", &pool.id], &program)
        .ok_or_else(|| ArlandaError::Internal("orca oracle PDA".into()))?;
    accounts.push(AccountMeta::readonly(oracle));

    let mut data = Vec::with_capacity(42);
    data.extend_from_slice(&anchor_discriminator("swap"));
    data.extend_from_slice(&amount_in.to_le_bytes());
    data.extend_from_slice(&min_amount_out.to_le_bytes());
    let limit = if a_to_b { WHIRLPOOL_MIN_SQRT_PRICE_X64 } else { WHIRLPOOL_MAX_SQRT_PRICE_X64 };
    data.extend_from_slice(&limit.to_le_bytes());
    data.push(1); // amount_specified_is_input
    data.push(a_to_b as u8);
    Ok(Instruction { program_id: program, accounts, data })
}

/// Orca Whirlpool `swap_v2` instruction: like v1 but names both token
/// programs (Token-2022 support), both mints, and the memo program.
/// Requires the pool's token programs (discovery reads mint owners).
pub fn orca_swap_v2_ix(
    pool: &SolanaPool,
    authority: &[u8; 32],
    token_account_a: &[u8; 32],
    token_account_b: &[u8; 32],
    amount_in: u64,
    min_amount_out: u64,
    a_to_b: bool,
) -> Result<Instruction, ArlandaError> {
    let (vault_a, vault_b, spacing, tick) = match (pool.vault_a, pool.vault_b, pool.tick_spacing, pool.tick_current) {
        (Some(a), Some(b), Some(s), Some(t)) => (a, b, s, t),
        _ => return Err(ArlandaError::Internal("orca swap_v2: pool missing on-chain state".into())),
    };
    let program = programs::orca_whirlpool();
    let start = tick_array_start(tick, spacing);
    let size = spacing as i32 * 88;
    let starts: [i32; 3] = if a_to_b {
        [start, start - size, start - 2 * size]
    } else {
        [start, start + size, start + 2 * size]
    };
    let mut accounts = vec![
        AccountMeta::readonly(pool.token_program_a.unwrap_or_else(programs::token)),
        AccountMeta::readonly(pool.token_program_b.unwrap_or_else(programs::token)),
        AccountMeta::readonly(pubkey("MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr")),
        AccountMeta::signer_writable(*authority),
        AccountMeta::writable(pool.id),
        AccountMeta::readonly(pool.mint_a),
        AccountMeta::readonly(pool.mint_b),
        AccountMeta::writable(*token_account_a),
        AccountMeta::writable(vault_a),
        AccountMeta::writable(*token_account_b),
        AccountMeta::writable(vault_b),
    ];
    for s in starts {
        let (pda, _) = find_program_address(
            &[b"tick_array", &pool.id, s.to_string().as_bytes()],
            &program,
        )
        .ok_or_else(|| ArlandaError::Internal("orca tick array PDA".into()))?;
        accounts.push(AccountMeta::writable(pda));
    }
    let (oracle, _) = find_program_address(&[b"oracle", &pool.id], &program)
        .ok_or_else(|| ArlandaError::Internal("orca oracle PDA".into()))?;
    accounts.push(AccountMeta::writable(oracle));

    let mut data = Vec::with_capacity(43);
    data.extend_from_slice(&anchor_discriminator("swap_v2"));
    data.extend_from_slice(&amount_in.to_le_bytes());
    data.extend_from_slice(&min_amount_out.to_le_bytes());
    let limit = if a_to_b { WHIRLPOOL_MIN_SQRT_PRICE_X64 } else { WHIRLPOOL_MAX_SQRT_PRICE_X64 };
    data.extend_from_slice(&limit.to_le_bytes());
    data.push(1); // amount_specified_is_input
    data.push(a_to_b as u8);
    data.push(0); // remaining_accounts_info: None
    Ok(Instruction { program_id: program, accounts, data })
}

/// Raydium CPMM `swap_base_input` instruction. Requires on-chain state
/// (vaults, amm_config, observation) — see discovery's CPMM state parser.
pub fn raydium_cpmm_swap_ix(
    pool: &SolanaPool,
    payer: &[u8; 32],
    input_token_account: &[u8; 32],
    output_token_account: &[u8; 32],
    amount_in: u64,
    min_amount_out: u64,
    a_to_b: bool,
) -> Result<Instruction, ArlandaError> {
    let (vault_a, vault_b, config, observation) =
        match (pool.vault_a, pool.vault_b, pool.amm_config, pool.observation) {
            (Some(a), Some(b), Some(c), Some(o)) => (a, b, c, o),
            _ => return Err(ArlandaError::Internal("cpmm swap: pool missing on-chain state".into())),
        };
    let program = programs::raydium_cpmm();
    let (authority, _) = find_program_address(&[b"vault_and_lp_mint_auth_seed"], &program)
        .ok_or_else(|| ArlandaError::Internal("cpmm authority PDA".into()))?;
    let (in_vault, out_vault, in_mint, out_mint, in_prog, out_prog) = if a_to_b {
        (
            vault_a,
            vault_b,
            pool.mint_a,
            pool.mint_b,
            pool.token_program_a.unwrap_or_else(programs::token),
            pool.token_program_b.unwrap_or_else(programs::token),
        )
    } else {
        (
            vault_b,
            vault_a,
            pool.mint_b,
            pool.mint_a,
            pool.token_program_b.unwrap_or_else(programs::token),
            pool.token_program_a.unwrap_or_else(programs::token),
        )
    };
    let accounts = vec![
        AccountMeta::signer_writable(*payer),
        AccountMeta::readonly(authority),
        AccountMeta::readonly(config),
        AccountMeta::writable(pool.id),
        AccountMeta::writable(*input_token_account),
        AccountMeta::writable(*output_token_account),
        AccountMeta::writable(in_vault),
        AccountMeta::writable(out_vault),
        AccountMeta::readonly(in_prog),
        AccountMeta::readonly(out_prog),
        AccountMeta::readonly(in_mint),
        AccountMeta::readonly(out_mint),
        AccountMeta::writable(observation),
    ];
    let mut data = Vec::with_capacity(24);
    data.extend_from_slice(&anchor_discriminator("swap_base_input"));
    data.extend_from_slice(&amount_in.to_le_bytes());
    data.extend_from_slice(&min_amount_out.to_le_bytes());
    Ok(Instruction { program_id: program, accounts, data })
}

/// SPL stake-pool `DepositSol` (instruction 14): SOL → LST mint leg.
/// `reserve_stake` / `manager_fee_account` come from the stake-pool state
/// account (discovery records them on the pool via vault fields:
/// vault_a = reserve stake, vault_b = manager fee account).
pub fn stake_pool_deposit_sol_ix(
    pool: &SolanaPool,
    funding_account: &[u8; 32],
    destination_lst_account: &[u8; 32],
    lamports: u64,
) -> Result<Instruction, ArlandaError> {
    let (reserve_stake, manager_fee) = match (pool.vault_a, pool.vault_b) {
        (Some(a), Some(b)) => (a, b),
        _ => return Err(ArlandaError::Internal("stake pool deposit: missing state".into())),
    };
    let program = programs::stake_pool();
    let (withdraw_authority, _) = find_program_address(&[&pool.id, b"withdraw"], &program)
        .ok_or_else(|| ArlandaError::Internal("stake pool withdraw PDA".into()))?;
    let accounts = vec![
        AccountMeta::writable(pool.id),
        AccountMeta::readonly(withdraw_authority),
        AccountMeta::writable(reserve_stake),
        AccountMeta::signer_writable(*funding_account),
        AccountMeta::writable(*destination_lst_account),
        AccountMeta::writable(manager_fee),
        AccountMeta::writable(*destination_lst_account), // referral = self
        AccountMeta::writable(pool.mint_b),              // pool mint (LST)
        AccountMeta::readonly(programs::system()),
        AccountMeta::readonly(programs::token()),
    ];
    let mut data = vec![14u8];
    data.extend_from_slice(&lamports.to_le_bytes());
    Ok(Instruction { program_id: program, accounts, data })
}

/// One pre-sized cycle leg for [`build_cycle_tx`].
pub struct CycleLeg<'a> {
    pub pool: &'a SolanaPool,
    /// 0 = mint_a in, 1 = mint_b in.
    pub in_idx: usize,
    pub amount_in: u64,
    pub min_amount_out: u64,
}

/// Build a multi-leg cycle transaction from pre-sized legs (amounts chained
/// from quotes by the caller). Token accounts are the payer's ATAs for each
/// leg's mints (created idempotently when `create_atas`). Enforces the
/// 1232-byte cap and prepends compute-budget instructions.
pub fn build_cycle_tx(
    payer: &[u8; 32],
    legs: &[CycleLeg<'_>],
    recent_blockhash: &[u8; 32],
    cu_limit: u32,
    cu_price_micro_lamports: u64,
    create_atas: bool,
) -> Result<Vec<u8>, ArlandaError> {
    let mut ixs = vec![set_compute_unit_limit_ix(cu_limit)];
    if cu_price_micro_lamports > 0 {
        ixs.push(set_compute_unit_price_ix(cu_price_micro_lamports));
    }
    let ata = |pool: &SolanaPool, side: usize| {
        let (mint, prog) = if side == 0 {
            (pool.mint_a, pool.token_program_a.unwrap_or_else(programs::token))
        } else {
            (pool.mint_b, pool.token_program_b.unwrap_or_else(programs::token))
        };
        associated_token_address(payer, &prog, &mint)
    };
    if create_atas {
        let mut seen: Vec<[u8; 32]> = Vec::new();
        for leg in legs {
            for side in [0usize, 1] {
                let (mint, prog) = if side == 0 {
                    (leg.pool.mint_a, leg.pool.token_program_a.unwrap_or_else(programs::token))
                } else {
                    (leg.pool.mint_b, leg.pool.token_program_b.unwrap_or_else(programs::token))
                };
                if !seen.contains(&mint) {
                    seen.push(mint);
                    ixs.push(create_ata_idempotent_ix(payer, payer, &mint, &prog));
                }
            }
        }
    }
    for leg in legs {
        let a_to_b = leg.in_idx == 0;
        let ix = match leg.pool.venue {
            SolanaVenue::OrcaWhirlpool => orca_swap_v2_ix(
                leg.pool,
                payer,
                &ata(leg.pool, 0),
                &ata(leg.pool, 1),
                leg.amount_in,
                leg.min_amount_out,
                a_to_b,
            )?,
            SolanaVenue::RaydiumCpmm => raydium_cpmm_swap_ix(
                leg.pool,
                payer,
                &ata(leg.pool, leg.in_idx),
                &ata(leg.pool, 1 - leg.in_idx),
                leg.amount_in,
                leg.min_amount_out,
                a_to_b,
            )?,
            SolanaVenue::StakePoolLst => {
                if !a_to_b {
                    return Err(ArlandaError::Internal(
                        "stake-pool redeem leg is not atomic; cannot encode in cycle tx".into(),
                    ));
                }
                stake_pool_deposit_sol_ix(leg.pool, payer, &ata(leg.pool, 1), leg.amount_in)?
            }
            SolanaVenue::RaydiumClmm | SolanaVenue::RaydiumAmmV4 => {
                return Err(ArlandaError::Internal(format!(
                    "{:?} swap encoding not yet proven; leg excluded from cycle tx",
                    leg.pool.venue
                )));
            }
        };
        ixs.push(ix);
    }
    build_legacy_tx(payer, &ixs, recent_blockhash)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::solana::pool::SolanaCurve;
    use crate::token_id::base58_encode;

    #[test]
    fn sha256_vectors() {
        // FIPS 180-4 examples.
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    #[test]
    fn anchor_swap_discriminator_known() {
        // Orca Whirlpool `swap` discriminator (published IDL).
        assert_eq!(anchor_discriminator("swap"), [248, 198, 158, 145, 225, 117, 135, 200]);
    }

    #[test]
    fn on_curve_basepoint_and_pda_off_curve() {
        // Ed25519 base point compressed y = 4/5: 0x586666...6666.
        let mut base = [0x66u8; 32];
        base[0] = 0x58;
        assert!(is_on_curve(&base));
        // Identity point y=1.
        let mut id = [0u8; 32];
        id[0] = 1;
        assert!(is_on_curve(&id));
        // A derived PDA is off-curve by construction, bump search terminates.
        let (pda, bump) = find_program_address(&[b"oracle", &[7u8; 32]], &programs::orca_whirlpool())
            .expect("pda");
        assert!(!is_on_curve(&pda));
        assert!(bump <= 255);
        // Deterministic.
        let again = find_program_address(&[b"oracle", &[7u8; 32]], &programs::orca_whirlpool()).unwrap();
        assert_eq!(pda, again.0);
    }

    #[test]
    fn legacy_tx_layout_and_size_cap() {
        let payer = [9u8; 32];
        let ix = set_compute_unit_limit_ix(400_000);
        let tx = build_legacy_tx(&payer, &[ix], &[3u8; 32]).unwrap();
        // 1 sig placeholder (64B) + header 3 + keys + blockhash + ixs.
        assert_eq!(tx[0], 1); // compact sig count
        assert!(tx.len() < MAX_TX_BYTES);
        assert_eq!(estimate_fee_lamports(400_000, 0), 5_000);
        assert_eq!(estimate_fee_lamports(400_000, 1000), 5_000 + 400);
        // Oversize: many distinct-account instructions blow the cap.
        let many: Vec<Instruction> = (0..40u8)
            .map(|i| Instruction {
                program_id: [i; 32],
                accounts: vec![AccountMeta::writable([i.wrapping_add(100); 32])],
                data: vec![0u8; 32],
            })
            .collect();
        assert!(build_legacy_tx(&payer, &many, &[3u8; 32]).is_err());
    }

    fn orca_pool() -> SolanaPool {
        SolanaPool {
            id: [7u8; 32],
            venue: SolanaVenue::OrcaWhirlpool,
            mint_a: pubkey("So11111111111111111111111111111111111111112"),
            mint_b: pubkey("EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v"),
            decimals_a: 9,
            decimals_b: 6,
            fee_ppm: 3000,
            curve: SolanaCurve::Concentrated { liquidity: 1_000_000_000_000, sqrt_price_x64: 1 << 63 },
            tvl_usd: 1_000_000.0,
            vault_a: Some([11u8; 32]),
            vault_b: Some([12u8; 32]),
            tick_spacing: Some(8),
            tick_current: Some(-20000),
            observation: None,
            amm_config: None,
            token_program_a: None,
            token_program_b: None,
        }
    }

    #[test]
    fn orca_swap_ix_shape_and_cycle_tx_fits() {
        let pool = orca_pool();
        let payer = [9u8; 32];
        let ix = orca_swap_ix(&pool, &payer, &[21u8; 32], &[22u8; 32], 1_000_000, 100_000, true).unwrap();
        assert_eq!(ix.accounts.len(), 11);
        assert_eq!(ix.data.len(), 42);
        assert_eq!(&ix.data[..8], &[248, 198, 158, 145, 225, 117, 135, 200]);
        // Two-leg cycle (swap forth and back) fits the 1232-byte cap.
        let legs = vec![
            CycleLeg { pool: &pool, in_idx: 0, amount_in: 1_000_000, min_amount_out: 100_000 },
            CycleLeg { pool: &pool, in_idx: 1, amount_in: 100_000, min_amount_out: 900_000 },
        ];
        let tx = build_cycle_tx(&payer, &legs, &[3u8; 32], DEFAULT_CU_LIMIT, 0, true).unwrap();
        assert!(tx.len() <= MAX_TX_BYTES, "tx {} bytes", tx.len());
        // ATA derivation is stable and mint-specific.
        let ata_sol = associated_token_address(&payer, &programs::token(), &pool.mint_a);
        let ata_usdc = associated_token_address(&payer, &programs::token(), &pool.mint_b);
        assert_ne!(ata_sol, ata_usdc);
        assert_eq!(base58_encode(&ata_sol).len() >= 32, true);
    }
}
