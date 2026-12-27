//! Ecosystem-agnostic token identity. `Copy` so the loop-solver hot loop keeps
//! stack-only keys. EVM tokens carry their 20-byte address; Cosmos tokens carry
//! a small interned id for their denom string; Solana tokens carry their raw
//! 32-byte mint pubkey (base58 is only a display/parse encoding).
use std::collections::HashMap;
use std::sync::{OnceLock, RwLock};
use alloy::primitives::Address;
use crate::errors::ArlandaError;

/// Interned id for a Cosmos denom string. Wraps a `u32` so it stays `Copy` and small.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, serde::Serialize)]
pub struct DenomId(u32);

/// Ecosystem-agnostic token identity.
///
/// - `Evm(Address)` — a 20-byte EVM address (Ethereum, Base, ZKsync, …)
/// - `Cosmos(DenomId)` — an interned Cosmos denom string (uosmo, ibc/…, …)
/// - `Solana([u8; 32])` — a Solana mint pubkey (wSOL, USDC, JitoSOL, …)
///
/// The type is `Copy` so the loop-solver hot loop can keep stack-only keys
/// in BTreeMap / HashSet without any heap allocation per token.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, serde::Serialize)]
pub enum TokenId {
    Evm(Address),
    Cosmos(DenomId),
    Solana([u8; 32]),
}


// ── base58 (Solana pubkey encoding) ─────────────────────────────────────────

const BASE58_ALPHABET: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

/// Encode raw bytes as base58 (Bitcoin/Solana alphabet). Leading zero bytes
/// become leading `1`s, per the base58check convention Solana pubkeys use.
pub fn base58_encode(bytes: &[u8]) -> String {
    let zeros = bytes.iter().take_while(|&&b| b == 0).count();
    // Base-256 → base-58 digit conversion (little-endian digit buffer).
    let mut digits: Vec<u8> = Vec::with_capacity(bytes.len() * 138 / 100 + 1);
    for &b in &bytes[zeros..] {
        let mut carry = b as u32;
        for d in digits.iter_mut() {
            carry += (*d as u32) << 8;
            *d = (carry % 58) as u8;
            carry /= 58;
        }
        while carry > 0 {
            digits.push((carry % 58) as u8);
            carry /= 58;
        }
    }
    let mut out = String::with_capacity(zeros + digits.len());
    out.extend(std::iter::repeat_n('1', zeros));
    out.extend(digits.iter().rev().map(|&d| BASE58_ALPHABET[d as usize] as char));
    out
}

/// Decode a base58 string to raw bytes. `None` on any non-alphabet character.
pub fn base58_decode(s: &str) -> Option<Vec<u8>> {
    let zeros = s.bytes().take_while(|&b| b == b'1').count();
    let mut bytes: Vec<u8> = Vec::with_capacity(s.len());
    for c in s.bytes().skip(zeros) {
        let mut carry = BASE58_ALPHABET.iter().position(|&a| a == c)? as u32;
        for b in bytes.iter_mut() {
            carry += (*b as u32) * 58;
            *b = (carry & 0xff) as u8;
            carry >>= 8;
        }
        while carry > 0 {
            bytes.push((carry & 0xff) as u8);
            carry >>= 8;
        }
    }
    let mut out = vec![0u8; zeros];
    out.extend(bytes.iter().rev());
    Some(out)
}

/// Parse a base58 Solana pubkey into its 32 raw bytes.
pub fn parse_pubkey(s: &str) -> Option<[u8; 32]> {
    let v = base58_decode(s.trim())?;
    v.try_into().ok()
}

// ── interner ────────────────────────────────────────────────────────────────

struct Interner {
    by_str: HashMap<String, u32>,
    by_id: Vec<String>,
}

fn interner() -> &'static RwLock<Interner> {
    static I: OnceLock<RwLock<Interner>> = OnceLock::new();
    I.get_or_init(|| {
        RwLock::new(Interner {
            by_str: HashMap::new(),
            by_id: Vec::new(),
        })
    })
}

// ── impl ────────────────────────────────────────────────────────────────────

impl TokenId {
    /// Construct an EVM token id from a 20-byte address.
    pub fn evm(a: Address) -> Self {
        TokenId::Evm(a)
    }

    /// Intern `denom` and return a Cosmos token id. Repeated calls with the
    /// same denom string return the same `DenomId` (i.e. they compare equal).
    pub fn cosmos(denom: &str) -> Self {
        // Fast path: already interned — only need a read lock.
        {
            let r = interner().read().unwrap();
            if let Some(&id) = r.by_str.get(denom) {
                return TokenId::Cosmos(DenomId(id));
            }
        }
        // Slow path: intern under write lock, with double-checked locking.
        let mut w = interner().write().unwrap();
        if let Some(&id) = w.by_str.get(denom) {
            return TokenId::Cosmos(DenomId(id));
        }
        let id = w.by_id.len() as u32;
        w.by_id.push(denom.to_string());
        w.by_str.insert(denom.to_string(), id);
        TokenId::Cosmos(DenomId(id))
    }

    /// Construct a Solana token id from a raw 32-byte mint pubkey.
    pub fn solana(mint: [u8; 32]) -> Self {
        TokenId::Solana(mint)
    }

    /// Construct a Solana token id from a base58 mint pubkey string.
    pub fn solana_base58(mint: &str) -> Option<Self> {
        parse_pubkey(mint).map(TokenId::Solana)
    }

    /// Return the underlying EVM address, or an error if this is not an EVM token.
    pub fn as_evm(&self) -> Result<Address, ArlandaError> {
        match self {
            TokenId::Evm(a) => Ok(*a),
            _ => Err(ArlandaError::Internal(
                "TokenId::as_evm() called on a non-EVM token — EVM-only path".into(),
            )),
        }
    }

    /// Return the raw mint pubkey, or `None` for non-Solana tokens.
    pub fn as_solana(&self) -> Option<[u8; 32]> {
        match self {
            TokenId::Solana(m) => Some(*m),
            _ => None,
        }
    }

    /// Return the denom string for a Cosmos token, or `None` for EVM tokens.
    pub fn denom(&self) -> Option<String> {
        match self {
            TokenId::Cosmos(DenomId(id)) => {
                interner().read().unwrap().by_id.get(*id as usize).cloned()
            }
            _ => None,
        }
    }
}

impl std::fmt::Display for TokenId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TokenId::Evm(a) => write!(f, "{a:?}"),
            TokenId::Cosmos(_) => write!(f, "{}", self.denom().unwrap_or_default()),
            TokenId::Solana(m) => write!(f, "{}", base58_encode(m)),
        }
    }
}

// ── tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::address;

    #[test]
    fn evm_roundtrip_and_as_evm() {
        let a = address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
        let t = TokenId::evm(a);
        assert_eq!(t.as_evm().unwrap(), a);
        assert!(matches!(t, TokenId::Evm(_)));
    }

    #[test]
    fn cosmos_intern_roundtrip_and_dedup() {
        let a = TokenId::cosmos("uosmo");
        let b = TokenId::cosmos("uosmo");
        let c = TokenId::cosmos("uatom");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(a.denom().unwrap(), "uosmo");
        assert!(a.as_evm().is_err());
    }

    #[test]
    fn is_copy_hash_ord() {
        let t = TokenId::cosmos("uosmo");
        let _copy = t;
        let _again = t;
        let mut s = std::collections::HashSet::new();
        s.insert(t);
        assert!(s.contains(&t));
        let mut v = [TokenId::cosmos("b"), TokenId::cosmos("a")];
        v.sort();
    }

    #[test]
    fn solana_base58_roundtrip_known_mints() {
        // wSOL and USDC mints (canonical mainnet addresses).
        for mint in [
            "So11111111111111111111111111111111111111112",
            "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v",
            "J1toso1uCk3RLmjorhTtrVwY9HJ7X8V9yYac6Y7kGCPn",
            "11111111111111111111111111111111",
        ] {
            let t = TokenId::solana_base58(mint).expect("valid mint");
            assert_eq!(t.to_string(), mint);
            assert!(t.as_solana().is_some());
            assert!(t.as_evm().is_err());
            assert_eq!(t.denom(), None);
        }
        // System program is 32 zero bytes.
        assert_eq!(
            TokenId::solana_base58("11111111111111111111111111111111").unwrap().as_solana(),
            Some([0u8; 32])
        );
        assert!(TokenId::solana_base58("not base58!!").is_none());
        assert!(TokenId::solana_base58("So111").is_none()); // too short
    }
}
