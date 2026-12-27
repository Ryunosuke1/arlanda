//! Ecosystem-agnostic token identity. `Copy` so the loop-solver hot loop keeps
//! stack-only keys. EVM tokens carry their 20-byte address; Cosmos and other
//! non-EVM tokens carry a small interned id for their denom / coin-type /
//! account string.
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
/// - `Generic(DenomId)` — an interned non-EVM token string for the
///   `crate::nonevm` adapters (Starknet felt address, Sui coin type, Tron
///   base58 address, NEAR account id, …). The string is chain-scoped by
///   convention: adapters intern `"<chain>:<id>"` (see
///   [`TokenId::generic`]) so identical raw ids on different chains never
///   collide in one graph.
///
/// The type is `Copy` so the loop-solver hot loop can keep stack-only keys
/// in BTreeMap / HashSet without any heap allocation per token.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, serde::Serialize)]
pub enum TokenId {
    Evm(Address),
    Cosmos(DenomId),
    Generic(DenomId),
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
        TokenId::Cosmos(Self::intern(denom))
    }

    /// Intern a non-EVM token id for `chain` (e.g. `"starknet"`, `"sui"`,
    /// `"tron"`, `"near"`) and return a Generic token id. The chain prefix
    /// is part of the interned string, so the same raw id on two chains
    /// yields distinct token ids.
    pub fn generic(chain: &str, id: &str) -> Self {
        TokenId::Generic(Self::intern(&format!("{chain}:{id}")))
    }

    fn intern(denom: &str) -> DenomId {
        // Fast path: already interned — only need a read lock.
        {
            let r = interner().read().unwrap();
            if let Some(&id) = r.by_str.get(denom) {
                return DenomId(id);
            }
        }
        // Slow path: intern under write lock, with double-checked locking.
        let mut w = interner().write().unwrap();
        if let Some(&id) = w.by_str.get(denom) {
            return DenomId(id);
        }
        let id = w.by_id.len() as u32;
        w.by_id.push(denom.to_string());
        w.by_str.insert(denom.to_string(), id);
        DenomId(id)
    }

    /// Return the underlying EVM address, or an error if this is a Cosmos token.
    pub fn as_evm(&self) -> Result<Address, ArlandaError> {
        match self {
            TokenId::Evm(a) => Ok(*a),
            TokenId::Cosmos(_) | TokenId::Generic(_) => Err(ArlandaError::Internal(
                "TokenId::as_evm() called on a non-EVM token — EVM-only path".into(),
            )),
        }
    }

    /// Return the interned string for a Cosmos/Generic token (denom, or
    /// `"<chain>:<id>"` for Generic), or `None` for EVM tokens.
    pub fn denom(&self) -> Option<String> {
        match self {
            TokenId::Cosmos(DenomId(id)) | TokenId::Generic(DenomId(id)) => {
                interner().read().unwrap().by_id.get(*id as usize).cloned()
            }
            TokenId::Evm(_) => None,
        }
    }
}

impl std::fmt::Display for TokenId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TokenId::Evm(a) => write!(f, "{a:?}"),
            TokenId::Cosmos(_) | TokenId::Generic(_) => {
                write!(f, "{}", self.denom().unwrap_or_default())
            }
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
    fn generic_intern_chain_scoped() {
        let a = TokenId::generic("sui", "0x2::sui::SUI");
        let b = TokenId::generic("sui", "0x2::sui::SUI");
        let c = TokenId::generic("aptos", "0x2::sui::SUI");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(a.denom().unwrap(), "sui:0x2::sui::SUI");
        assert!(a.as_evm().is_err());
        // Generic and Cosmos never collide even on the same raw string.
        assert_ne!(a, TokenId::cosmos("sui:0x2::sui::SUI"));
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
}
