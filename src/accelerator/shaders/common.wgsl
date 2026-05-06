struct Pool {
    pool_type: u32,
    token0_idx: u32,
    token1_idx: u32,
    fee_bps: u32,
    reserve0: f32,
    reserve1: f32,
    extra_param: f32,
    padding: u32,
}

@group(0) @binding(0) var<storage, read> pools: array<Pool>;
@group(0) @binding(1) var<storage, read> prices: array<f32>;
@group(0) @binding(2) var<storage, read_write> residuals: array<atomic<i32>>;

const SCALING_FACTOR: f32 = 1000000.0;

@compute @workgroup_size(64)
fn compute_residuals(@builtin(global_invocation_id) global_id: vec3<u32>) {
    let pool_idx = global_id.x;
    if (pool_idx >= arrayLength(&pools)) {
        return;
    }

    let pool = pools[pool_idx];
    let p0 = prices[pool.token0_idx];
    let p1 = prices[pool.token1_idx];

    var deltas = vec2<f32>(0.0, 0.0);

    if (pool.pool_type == 0u) { // UniswapV2
        deltas = compute_uniswap_v2_delta(p0, p1, pool.reserve0, pool.reserve1);
    } else if (pool.pool_type == 1u) { // Curve
        deltas = compute_curve_delta(p0, p1, pool.reserve0, pool.reserve1, pool.extra_param);
    } else if (pool.pool_type == 2u) { // UniswapV3
        // extra_param is used for current_sqrt_p in V3
        deltas = compute_uniswap_v3_delta(p0, p1, pool.extra_param, pool.reserve0); // reserve0 is L
    }

    let d0_fixed = i32(deltas.x * SCALING_FACTOR);
    let d1_fixed = i32(deltas.y * SCALING_FACTOR);

    atomicAdd(&residuals[pool.token0_idx], d0_fixed);
    atomicAdd(&residuals[pool.token1_idx], d1_fixed);
}
