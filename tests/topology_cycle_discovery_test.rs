use alloy::primitives::{Address, U256};
use arlanda::pool::AnyPool;
use arlanda::pools::UniswapV2Pool;
use arlanda::topology::{build_graph, discover_candidates, marginal_weight, TopologyConfig};
use arlanda::Chain;

fn addr(n: u8) -> Address {
    let mut bytes = [0u8; 20];
    bytes[19] = n;
    Address::from(bytes)
}

fn units(v: u64) -> U256 {
    U256::from(v) * U256::from(10u128.pow(18))
}

#[test]
fn test_marginal_weight_fee_aware() {
    let (_, eff_no_fee) = marginal_weight(1.01, 0).unwrap();
    let (_, eff_with_fee) = marginal_weight(1.01, 30).unwrap();
    assert!(eff_no_fee > eff_with_fee);
}

#[test]
fn test_negative_cycle_discovery_and_max_hops() {
    let t_a = addr(1);
    let t_b = addr(2);
    let t_c = addr(3);

    let p_ab = AnyPool::UniswapV2(UniswapV2Pool::new(
        Chain::Ethereum, addr(11), t_a, t_b, 18, 18,
        units(1_000_000u64), units(1_000_000u64),
    ));
    let p_bc = AnyPool::UniswapV2(UniswapV2Pool::new(
        Chain::Ethereum, addr(12), t_b, t_c, 18, 18,
        units(1_000_000u64), units(3_000_000u64),
    ));
    let p_ca = AnyPool::UniswapV2(UniswapV2Pool::new(
        Chain::Ethereum, addr(13), t_c, t_a, 18, 18,
        units(1_000_000u64), units(800_000u64),
    ));

    let graph = build_graph(&[p_ab, p_bc, p_ca], &TopologyConfig::unfiltered());
    let cfg = TopologyConfig {
        max_candidates: 8,
        max_hops: 8,
        search_budget: 10_000,
        overlap_threshold: 0.7,
        allowed_tokens: None,
        };
    let (cycles, report) = discover_candidates(&graph, &cfg);

    assert!(report.raw_cycle_count >= report.topk_cycle_count);
    assert!(!cycles.is_empty(), "expected at least one negative cycle");
    assert!(cycles.iter().all(|c| c.hop_count <= 8));
    assert!(cycles.iter().any(|c| c.total_weight < 0.0));
}

#[test]
fn test_topk_limit_and_dedup() {
    let t_a = addr(1);
    let t_b = addr(2);
    let t_c = addr(3);
    let t_d = addr(4);

    let pools = vec![
        AnyPool::UniswapV2(UniswapV2Pool::new(
            Chain::Ethereum, addr(21), t_a, t_b, 18, 18,
            units(1_000_000u64), units(1_400_000u64),
        )),
        AnyPool::UniswapV2(UniswapV2Pool::new(
            Chain::Ethereum, addr(22), t_b, t_c, 18, 18,
            units(1_000_000u64), units(1_500_000u64),
        )),
        AnyPool::UniswapV2(UniswapV2Pool::new(
            Chain::Ethereum, addr(23), t_c, t_a, 18, 18,
            units(1_000_000u64), units(700_000u64),
        )),
        AnyPool::UniswapV2(UniswapV2Pool::new(
            Chain::Ethereum, addr(24), t_a, t_d, 18, 18,
            units(1_000_000u64), units(1_300_000u64),
        )),
        AnyPool::UniswapV2(UniswapV2Pool::new(
            Chain::Ethereum, addr(25), t_d, t_c, 18, 18,
            units(1_000_000u64), units(1_300_000u64),
        )),
    ];

    let graph = build_graph(&pools, &TopologyConfig::unfiltered());
    let cfg = TopologyConfig {
        max_candidates: 1,
        max_hops: 8,
        search_budget: 10_000,
        overlap_threshold: 0.7,
        allowed_tokens: None,
        };
    let (cycles, report) = discover_candidates(&graph, &cfg);
    assert!(report.dedup_cycle_count >= report.topk_cycle_count);
    assert!(cycles.len() <= 1);
}

#[test]
fn test_search_budget_can_early_stop() {
    let t_a = addr(1);
    let t_b = addr(2);
    let t_c = addr(3);

    let pools = vec![
        AnyPool::UniswapV2(UniswapV2Pool::new(
            Chain::Ethereum, addr(31), t_a, t_b, 18, 18,
            units(1_000_000u64), units(1_100_000u64),
        )),
        AnyPool::UniswapV2(UniswapV2Pool::new(
            Chain::Ethereum, addr(32), t_b, t_c, 18, 18,
            units(1_000_000u64), units(1_100_000u64),
        )),
        AnyPool::UniswapV2(UniswapV2Pool::new(
            Chain::Ethereum, addr(33), t_c, t_a, 18, 18,
            units(1_000_000u64), units(900_000u64),
        )),
    ];

    let graph = build_graph(&pools, &TopologyConfig::unfiltered());
    let cfg = TopologyConfig {
        max_candidates: 4,
        max_hops: 8,
        search_budget: 1,
        overlap_threshold: 0.7,
        allowed_tokens: None,
        };
    let (_, report) = discover_candidates(&graph, &cfg);
    assert!(report.search_iterations <= 1);
    if report.search_iterations == 1 {
        assert!(report.budget_exhausted);
    }
}
