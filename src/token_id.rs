//! Ecosystem-agnostic token identity. `Copy` so the loop-solver hot loop keeps
//! stack-only keys. EVM tokens carry their 20-byte address; Cosmos tokens carry
//! a small interned id for their denom string.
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
///
/// The type is `Copy` so the loop-solver hot loop can keep stack-only keys
/// in BTreeMap / HashSet without any heap allocation per token.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, serde::Serialize)]
pub enum TokenId {
    Evm(Address),
    Cosmos(DenomId),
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

    /// Return the underlying EVM address, or an error if this is a Cosmos token.
    pub fn as_evm(&self) -> Result<Address, ArlandaError> {
        match self {
            TokenId::Evm(a) => Ok(*a),
            TokenId::Cosmos(_) => Err(ArlandaError::Internal(
                "TokenId::as_evm() called on a Cosmos token — EVM-only path".into(),
            )),
        }
    }

    /// Return the denom string for a Cosmos token, or `None` for EVM tokens.
    pub fn denom(&self) -> Option<String> {
        match self {
            TokenId::Cosmos(DenomId(id)) => {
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
            TokenId::Cosmos(_) => write!(f, "{}", self.denom().unwrap_or_default()),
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
        let mut v = vec![TokenId::cosmos("b"), TokenId::cosmos("a")];
        v.sort();
    }
}
