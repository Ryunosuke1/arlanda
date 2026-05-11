fn compute_uniswap_v3_delta(p0: f32, p1: f32, current_sqrt_p: f32, liq: f32) -> vec2<f32> {
    if (liq <= 0.0) {
        return vec2<f32>(0.0, 0.0);
    }

    let target_price = p0 / p1;
    let target_sqrt_p = sqrt(target_price);

    // delta_x = L * (1/sqrt(P_target) - 1/sqrt(P_current))
    // delta_y = L * (sqrt(P_target) - sqrt(P_current))
    let delta_x = liq * (1.0 / target_sqrt_p - 1.0 / current_sqrt_p);
    let delta_y = liq * (target_sqrt_p - current_sqrt_p);

    return vec2<f32>(delta_x, delta_y);
}
