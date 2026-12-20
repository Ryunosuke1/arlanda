# Railway speed test (unichain-weth, simulation only)

Purpose: measure resident validation speed from Railway US East, where a
ping service measured eth_blockNumber at Unichain 34-62 ms / Monad
43-77 ms, vs 830-910 ms median from the VM (2026-12-19). VM baseline:
analytic tick 33-47 ms, Unichain CONFIRM ~35 s warm (workers 16).

## Deploy (Railway dashboard)

1. New service in the existing project -> GitHub repo `Ryunosuke1/arlanda`,
   branch `feature/railway-speed-test`.
2. Railway reads `railway.json`: Dockerfile builder with
   `Dockerfile.railway`, start `/app/railway-run.sh`, healthcheck
   `/health` (300 s timeout; discovery runs before first tick but the
   health server starts immediately).
3. No variables need to be set: profile env is baked into the Dockerfile
   (public endpoints only, no secrets). Do NOT set ARBITRAGE_ROUTER,
   PRIVATE_KEY or SUBMIT_TX; the entrypoint unsets them regardless.
4. Generate a public domain if you want to ping `/health` to wake the
   service (free-plan serverless sleep cannot be disabled).

## Profile

unichain-weth only: CHAIN=unichain, DEX_ONLY as in resident-watch,
RPC/WS publicnode + drpc WS, MAX_CANDIDATES=1024, SEARCH_BUDGET=500000,
REVM_PARALLEL_WORKERS=16, WS_SUB analytic tick 5 s, confirm >= $0.1 NET of
estimated gas with no cooldown (one validation in flight at a time,
analytic ticks continue during it; WS_TICK_MS overrides the tick
interval), full validation every 20 ticks. Logs go to stdout,
including `ALERT net_candidate ... best_net=` lines.

## Limits

Free plan: 1 CPU, 0.512 GB RAM, $5 credit, US East fixed, serverless
sleep. Resident RSS on the VM is 68-92 MB per profile, so one profile
fits RAM; CPU is the unknown (VM analytic tick is 33-47 ms on shared
1.5 CPU). Watch credit burn: egress is billed against the $5 credit.

## Compare

From deploy logs: discovery pool count/time, analytic tick ms, CONFIRM
seconds, revm cache hit rate, timeouts. Success = CONFIRM well under
the VM's ~35 s warm.

## Confirm threshold / search budget (2026-12-20)

Confirm trigger lowered $5 -> $0.1, now on the analytic figure NET of
estimated execution gas (DEX fees were already inside the analytic
Möbius composition; gas = estimate_cycle_gas x cached gas price,
ANALYTIC_GAS_TTL_SECS=30 / ANALYTIC_GAS_PRICE_WEI pin; OP-stack L1 data
fee still excluded, as in validation). SEARCH_BUDGET 200000 -> 500000:
on the VM (Unichain, shared CPU, resident profiles running) candidate
cycles went 59 -> 333 and analytic tick median ~60 ms -> ~450 ms
(1M: 672 cycles, ~810 ms median, spikes 1.8 s; 5M+cap2048: 1981 cycles,
~2.7 s). Best analytic barely moved ($9.95 -> $10.01, known phantom),
so 500k is the tick-budget compromise; cap stays 1024 (not binding at
500k). VM resident run-watch.sh needs the same env change on deploy
(WS_CONFIRM_USD=0.1, SEARCH_BUDGET=500000).
