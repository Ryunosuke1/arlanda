fn stableswap_invariant(x: f32, y: f32, amp: f32) -> f32 {
    let sum_xy = x + y;
    if (sum_xy == 0.0) {
        return 0.0;
    }
    let prod_xy = x * y;
    return amp * 2.0 * sum_xy + 4.0 * amp * prod_xy / sum_xy;
}

fn compute_curve_delta(p0: f32, p1: f32, r0: f32, r1: f32, amp: f32) -> vec2<f32> {
    if (r0 <= 0.0 || r1 <= 0.0) {
        return vec2<f32>(0.0, 0.0);
    }

    let target_ratio = p0 / p1;
    let d = stableswap_invariant(r0, r1, amp);

    var r0_eq = r0;
    for (var i = 0; i < 10; i = i + 1) {
        let r1_eq = target_ratio * r0_eq;
        let inv = stableswap_invariant(r0_eq, r1_eq, amp);

        if (abs(inv - d) < 1e-4) {
            break;
        }

        let f = inv - d;
        let sum_xy = r0_eq + r1_eq;
        var df_dr0 = 1.0;
        if (sum_xy != 0.0) {
            df_dr0 = amp * 2.0 * (1.0 + target_ratio) + 4.0 * amp * (target_ratio * r0_eq - r0_eq) / sum_xy;
        }

        if (df_dr0 != 0.0) {
            r0_eq = r0_eq - f / df_dr0 * 0.5;
        }
    }

    let r1_eq = target_ratio * r0_eq;
    return vec2<f32>(r0_eq - r0, r1_eq - r1);
}
