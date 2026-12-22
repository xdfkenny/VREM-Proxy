//! Deterministic synthetic P-wave generator used by the unit grid and the
//! `eew-bench` binary. The generator is calibrated to VREM's own attenuation
//! law so the benchmark measures estimator consistency and source recovery,
//! not agreement with an independent wave-propagation code.

/// Deterministic LCG in [-1, 1) — no rand dependency.
pub fn lcg(state: &mut u64) -> f64 {
    *state = state
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    ((*state >> 11) as f64 / (1u64 << 53) as f64) * 2.0 - 1.0
}

/// Returns `(z, n, e)` acceleration samples in m/s²: 35 s of noise followed by
/// a 5 s decaying P wavelet. `azimuth_deg` is the station→source back-azimuth;
/// `jitter` multiplies the target tau_c.
pub fn synthetic_p(
    mag: f64,
    hypocentral_km: f64,
    azimuth_deg: f64,
    incidence_deg: f64,
    sr: f64,
    noise_accel: f64,
    jitter: f64,
    seed: u64,
) -> (Vec<f64>, Vec<f64>, Vec<f64>) {
    let mut s = seed;
    let total_s = 40.0;
    let pre_s = 35.0;
    let total = (total_s * sr) as usize;
    let pga_target_gal = 1.657 * (1.533 * mag).exp() * hypocentral_km.powf(-1.607);
    let pga_target_ms2 = pga_target_gal / 100.0;
    let tau_c_target = 10f64.powf((mag - 5.3) / 3.09) * (1.0 + jitter);
    let f0 = (1.0 / tau_c_target).clamp(0.25, 8.0);
    let inc = incidence_deg.to_radians();
    let az = azimuth_deg.to_radians();
    // Direction away from source at station: opposite the station->source
    // azimuth `az`, vertical up (cos i).
    let dir_e = -inc.sin() * az.sin();
    let dir_n = -inc.sin() * az.cos();
    let dir_z = inc.cos();
    let mut z = Vec::with_capacity(total);
    let mut n = Vec::with_capacity(total);
    let mut e = Vec::with_capacity(total);
    let mut signal = vec![0.0f64; total];
    let onset = (pre_s * sr) as usize;
    let mut peak = 0.0f64;
    for i in 0..total {
        if i < onset {
            continue;
        }
        let t = (i - onset) as f64 / sr;
        let env = (1.0 - (-t / 0.08).exp()) * (-t / 1.4).exp();
        let val = env * (2.0 * std::f64::consts::PI * f0 * t).sin();
        signal[i] = val;
        peak = peak.max(val.abs());
    }
    let scale = if peak > 1e-12 { pga_target_ms2 / peak } else { 0.0 };
    for i in 0..total {
        let noise_z = noise_accel * lcg(&mut s);
        let noise_n = noise_accel * lcg(&mut s);
        let noise_e = noise_accel * lcg(&mut s);
        let a = signal[i] * scale;
        z.push(a * dir_z + noise_z);
        n.push(a * dir_n + noise_n);
        e.push(a * dir_e + noise_e);
    }
    (z, n, e)
}

/// The 72-case validation grid used by tests and `eew-bench`.
pub fn grid_cases() -> Vec<(f64, f64, f64, f64, f64, f64, u64)> {
    let sr = 50.0;
    let mut seed = 11u64;
    let mut out = Vec::new();
    for mi in 0..6 {
        let mag = 3.5 + mi as f64 * 0.75;
        for &dist in &[25.0, 50.0, 100.0, 150.0] {
            for ai in 0..3 {
                let az = 25.0 + ai as f64 * 115.0 + mi as f64 * 7.0;
                let inc = 35.0 + (mi as f64 * 5.0) % 25.0;
                let jitter = ((lcg(&mut seed) * 0.10) + 0.02).clamp(-0.12, 0.12);
                out.push((mag, dist, az, inc, sr, jitter, seed));
                seed = seed.wrapping_add(97);
            }
        }
    }
    out
}
