fn compute_uniswap_v2_delta(p0: f32, p1: f32, r0: f32, r1: f32) -> vec2<f32> {
    if (r0 <= 0.0 || r1 <= 0.0) {
        return vec2<f32>(0.0, 0.0);
    }
    let target_price = p0 / p1;
    let current = r1 / r0;
    let gamma = 0.997;
    
    if (target_price < gamma * current) {
        let next_r0 = sqrt(gamma * r0 * r1 / target_price);
        let d0 = (next_r0 - r0) / gamma;
        let d1 = (r0 * r1 / (r0 + gamma * d0)) - r1;
        return vec2<f32>(d0, d1);
    } else if (target_price > current / gamma) {
        let next_r1 = sqrt(target_price * gamma * r0 * r1);
        let d1 = (next_r1 - r1) / gamma;
        let d0 = (r0 * r1 / (r1 + gamma * d1)) - r0;
        return vec2<f32>(d0, d1);
    }
    return vec2<f32>(0.0, 0.0);
}
