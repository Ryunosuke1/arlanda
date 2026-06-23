//! Astroport (CosmWasm DEX on Neutron and other Cosmos chains) pool models.
//!
//! Astroport pairs come in several `pair_type`s; we model the two whose swap
//! math has a clean closed form:
//!
//! * `xyk`    — constant-product (the same `x·y=k` curve as a 50/50 GAMM / V2).
//! * `stable` — Curve StableSwap invariant WITH an amplification coefficient `A`
//!   (NOT the Solidly cubic the Osmosis stable legs use).
//!
//! Concentrated / PCL / custom pairs are detected-and-ignored upstream (their
//! swap math needs the on-chain contract simulation, not a closed form), so no
//! pool type exists for them here.
//!
//! Tokens are interned Cosmos denoms ([`crate::token_id::TokenId::Cosmos`]):
//! native denoms keep their denom string, CW20 tokens use their bech32 contract
//! address string as identity. Quotes use `f64`, consistent with the engine's
//! analytic / loop-solver leg math.

pub mod discovery;
pub mod stable;
pub mod xyk;
