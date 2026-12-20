# Superchain interop testnet cross-chain leg proof (2026-12-20)

## State of interop

- Lagoon hardfork (Upgrade 22) activated on Sepolia **2026-12-10 16:00:01 UTC**;
  **OP Sepolia (11155420) <-> Unichain Sepolia (1301)** form the testnet
  interop dependency set. Ink/Soneium activate Lagoon without interop.
- Mainnet: OP Mainnet <-> Unichain, Lagoon scheduled **2027-01-11 16:00:01 UTC**.
  No mainnet interop before that; nothing here authorizes mainnet use.
- Source: https://docs.optimism.io/notices/upgrade-22
- Predeploys (verified on-chain, both chains, proxy code present):
  CrossL2Inbox `0x4200..0022`, L2ToL2CrossDomainMessenger `0x4200..0023`,
  SuperchainETHBridge `0x4200..0024`, ETHLiquidity `0x4200..0025`,
  SuperchainTokenBridge `0x4200..0028`, UndeliveredMessageExporter `0x4200..0030`.

## Proof: ETH roundtrip leg OP Sepolia <-> Unichain Sepolia

Dedicated test wallet, testnet only. Script: `scripts/interop-proof.mjs`
(viem + @eth-optimism/viem; key via `PRIVATE_KEY` env).

| step | tx | result |
|---|---|---|
| Leg A initiating `sendETH(0.002, 1301)` on OP Sepolia | `0xc0d88e809e7adc2cfebe3cfd3867513bc0af8fcda669a2f9c2f5007daf11968a` | success, gas 111,211 |
| Leg A relay on Unichain Sepolia | `0xbf16864182ef32ddd1c16de4066d2f5228af0d81428b3a18db3134b19f8bdd7c` | success, gas 173,256 |
| Leg B initiating `sendETH(0.001, 11155420)` on Unichain Sepolia | `0x9c062f257fec757ebc52fe95477a68177f3c873522c1bf59520d88e7e3a508b8` | success, gas 111,223 |
| Leg B relay on OP Sepolia | `0x6f0fa5ca60b163aadbf37537b75ad8c6010ab62c883a8a0cd0132224039807d0` | success, gas 173,268 |

Balance evidence: Unichain Sepolia 0.004 (L1 bridge gas funding) ->
0.004999571250772525 after +0.002 leg A, -0.001 leg B, minus gas.
OP Sepolia 0.006815722869174365 -> 0.007815546960583782 after leg B
relay (+0.001 minus relay gas). Both directions mint on destination.

## Findings that shape a cross-chain cycle leg

1. **No autorelayer on the testnet pair** (60s wait, nothing relayed).
   Manual relay via `buildExecutingMessage` + `relayCrossDomainMessage`
   works; relay tx needs destination-chain gas, so the destination must
   be pre-funded (here: L1 Sepolia -> Unichain Sepolia canonical bridge
   `0xea58fcA6849d79EAd1f26608855c2D6407d54Ce2`, ~70s to land).
2. **A relayed interop message cannot call `sendETH`** (docs: relay
   reverts). A cross-chain cycle is therefore *not* one atomic tx:
   it is initiating tx -> relay -> initiating tx -> relay, with price
   risk between legs. Flash-loan-style atomicity across chains is not
   available through this path; capital must sit on both chains.
3. `buildExecutingMessage` immediately after the initiating receipt
   fails with BlockNotFound on public RPC (block lookup lag). Retry
   with backoff (~10s) succeeds.
4. Balance reads right after a relay receipt lag the mint; re-read
   after a few seconds before asserting deltas.
5. `sendETH` does not validate the destination is in the interop set;
   ETH sent outside the set is lost (refund only after 8-day expiry
   via `refundETH`). Encoder must hard-check the dependency set.
6. Gas: initiating ~111k, relay ~173k per leg on testnet.

## Next steps (not in this PR)

- Model interop ETH leg as a linear 1:1 edge between chain graphs
  (two initiating+relay pairs, latency/gas accounted, non-atomic).
- SuperchainTokenBridge / SuperchainERC20 leg for token cycles.
- Re-measure at mainnet Lagoon activation (2027-01-11) before any
  mainnet consideration; mainnet execution still needs explicit approval.
