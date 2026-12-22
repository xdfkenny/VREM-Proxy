//! Native single-station earthquake early warning (E3WS-inspired physics).
//!
//! The published E3WS system (Lara et al., 2023, JGR Solid Earth) estimates,
//! from the first 3 s of a P wave on one station, whether an event is present,
//! its magnitude, epicentral distance, depth and back-azimuth. This module is
//! a native mathematical implementation of the same idea — no Python, no ONNX,
//! no scikit-learn runtime — built for the Rust server hot path:
//!
//!   1. One-pole high-pass at 0.075 Hz (tilt / DC removal), same as
//!      `node/onsite_eew.py`.
//!   2. STA/LTA P trigger on the vertical component (1 s / 30 s, ratio 4).
//!   3. AIC pick refinement around the trigger.
//!   4. 3 s feature window: Pd, PGV, PGA, tau_c, predominant period tau_p,
//!      Arias intensity, CAV, SNR.
//!   5. 3-component polarization: back-azimuth, incidence and rectilinearity
//!      from the covariance matrix of the first 1.5 s of the P wave.
//!   6. Magnitude from the regional tau_c regression; hypocentral distance by
//!      inverting VREM's calibrated PGA attenuation; epicentre from station +
//!      back-azimuth + epicentral distance. Depth is an explicit assumption
//!      when the single station cannot constrain it (the output says so).
//!
//! Every detection carries `magnitude_uncalibrated` and `depth_assumed` so a
//! consumer never mistakes a single-station estimate for an authoritative one.
//! `server/src/bin/eew_bench.rs` measures the estimator against synthetic
//! ground truth and reports the accuracy with the method attached.

use serde::{Deserialize, Serialize};

use crate::attenuation::{
    destination, estimate_shaking, intensity_float_to_mmi, invert_pga_distance_km,
};

pub const G0: f64 = 9.80665;

/// Station location required to turn (distance, back-azimuth) into coordinates.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StationInfo {
    #[serde(default)]
    pub id: Option<String>,
    pub latitude: f64,
    pub longitude: f64,
}

/// Tunables. Every value has a reason in the comments; partial JSON is merged
/// with the defaults when the HTTP endpoint accepts an override.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct EewConfig {
    /// Corner of the one-pole high-pass (Hz). 0.075 Hz removes tilt/DC without
    /// touching the 1–8 Hz P-wave band VREM's detector operates in.
    pub hp_hz: f64,
    pub sta_s: f64,
    pub lta_s: f64,
    pub trigger_ratio: f64,
    pub min_sta: f64,
    /// Analysis window after the pick (seconds). 3 s is the E3WS contract.
    pub window_s: f64,
    pub refractory_s: f64,
    pub min_pd_cm: f64,
    /// tau_c -> magnitude (distance independent). Generic literature pair
    /// from `node/onsite_eew.py`, kept uncalibrated for Venezuela.
    pub tau_a: f64,
    pub tau_b: f64,
    pub mag_min: f64,
    pub mag_max: f64,
    /// Depth assumed when converting hypocentral distance to epicentral
    /// distance; reported as `depth_assumed: true`.
    pub depth_assumed_km: f64,
    /// Optional station coordinates for epicentre solution.
    pub station: Option<StationInfo>,
    /// Calibration / robustness knobs. Defaults are neutral; benchmark tools
    /// and the server env can override them without rebuilding.
    pub pga_log10_bias: f64,
    pub distance_scale: f64,
    pub magnitude_bias: f64,
    /// Literature scatter used as the stated 1-sigma uncertainty (dex / km).
    pub magnitude_sigma: f64,
    pub distance_sigma_frac: f64,
    pub distance_sigma_floor_km: f64,
    /// Input should include at least this much pre-event signal for the LTA
    /// to settle; used by documentation/benchmarks, not a hard gate.
    pub warmup_s: f64,
}

impl Default for EewConfig {
    fn default() -> Self {
        Self {
            hp_hz: 0.075,
            sta_s: 1.0,
            lta_s: 30.0,
            trigger_ratio: 4.0,
            min_sta: 1e-6,
            window_s: 3.0,
            refractory_s: 45.0,
            min_pd_cm: 0.002,
            tau_a: 3.09,
            tau_b: 5.3,
            mag_min: 2.0,
            mag_max: 7.5,
            depth_assumed_km: 15.0,
            station: None,
            pga_log10_bias: 0.0,
            distance_scale: 1.0,
            magnitude_bias: 0.0,
            magnitude_sigma: 0.34,
            distance_sigma_frac: 0.25,
            distance_sigma_floor_km: 5.0,
            warmup_s: 30.0,
        }
    }
}

/// Wire result of one single-station EEW analysis.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EewEstimate {
    pub detected: bool,
    pub method: String,
    pub model_ref: String,
    pub station_id: Option<String>,
    pub sample_rate_hz: f64,
    pub window_s: f64,
    /// Time from the trigger sample to the end of the analysis window.
    pub latency_s: f64,
    /// Refined P pick, ms relative to the first fed sample's clock origin.
    pub pick_ms: f64,
    /// Trigger sample, ms relative to the fed chunk clock.
    pub trigger_ms: f64,
    // --- measured features -------------------------------------------------
    pub pga_gal: f64,
    pub pgv_cm_s: f64,
    pub pd_cm: f64,
    pub tau_c_s: f64,
    pub tau_p_s: f64,
    pub snr: f64,
    pub snr_db: f64,
    pub arias_intensity_m_s: f64,
    pub cav_cm_s: f64,
    // --- polarization ------------------------------------------------------
    pub back_azimuth_deg: f64,
    pub back_azimuth_opposite_deg: f64,
    pub back_azimuth_ambiguous: bool,
    pub rectilinearity: f64,
    pub incidence_deg: f64,
    // --- source estimates --------------------------------------------------
    pub magnitude: f64,
    pub magnitude_sigma: f64,
    pub magnitude_uncalibrated: bool,
    pub magnitude_method: String,
    pub depth_km: f64,
    pub depth_assumed: bool,
    pub hypocentral_distance_km: f64,
    pub epicentral_distance_km: f64,
    pub distance_sigma_km: f64,
    pub epicenter_latitude: Option<f64>,
    pub epicenter_longitude: Option<f64>,
    // --- station ground motion --------------------------------------------
    pub shindo_at_station: f64,
    pub mmi_at_station: u8,
    pub threat: String,
    pub confidence: f64,
    pub calibration: String,
    pub note: String,
}

/// Output of the 3 s feature extractor before source inference.
#[derive(Clone, Debug)]
pub struct WindowFeatures {
    pub pga_gal: f64,
    pub pgv_cm_s: f64,
    pub pd_cm: f64,
    pub tau_c_s: f64,
    pub tau_p_s: f64,
    pub snr: f64,
    pub snr_db: f64,
    pub arias_intensity_m_s: f64,
    pub cav_cm_s: f64,
    pub back_azimuth_deg: f64,
    pub back_azimuth_opposite_deg: f64,
    pub rectilinearity: f64,
    pub incidence_deg: f64,
    pub h_v_ratio: f64,
}

fn highpass_alpha(sr: f64, hp_hz: f64) -> f64 {
    let dt = 1.0 / sr;
    let rc = 1.0 / (2.0 * std::f64::consts::PI * hp_hz);
    rc / (rc + dt)
}

/// Remove a least-squares linear trend in place.
pub fn detrend(a: &mut [f64]) {
    let n = a.len() as f64;
    if a.len() < 3 {
        for v in a.iter_mut() {
            *v = 0.0;
        }
        return;
    }
    let sx = (n - 1.0) * n / 2.0;
    let sxx = (n - 1.0) * n * (2.0 * n - 1.0) / 6.0;
    let sy: f64 = a.iter().sum();
    let sxy: f64 = a.iter().enumerate().map(|(i, v)| i as f64 * v).sum();
    let denom = n * sxx - sx * sx;
    let m = if denom == 0.0 { 0.0 } else { (n * sxy - sx * sy) / denom };
    let b = (sy - m * sx) / n;
    for (i, v) in a.iter_mut().enumerate() {
        *v -= m * i as f64 + b;
    }
}

/// Cumulative integral (trapezoid-free, same convention as onsite_eew.py).
fn integrate(a: &[f64], sr: f64) -> Vec<f64> {
    let dt = 1.0 / sr;
    let mut out = Vec::with_capacity(a.len());
    let mut acc = 0.0;
    for &x in a {
        acc += x * dt;
        out.push(acc);
    }
    detrend(&mut out);
    out
}

/// Predominant period from the velocity spectrum of the 3 s window.
pub fn predominant_period(velocity: &[f64], sr: f64) -> f64 {
    let n = velocity.len();
    if n < 8 {
        return 0.0;
    }
    let mean = velocity.iter().sum::<f64>() / n as f64;
    let mut best_f = 0.0;
    let mut best_p = -1.0;
    // 0.15 .. 10 Hz, 200 log-spaced bins: resolution is enough to locate the
    // peak, and the parabolic interpolation below improves it further.
    let f_lo = 0.15f64;
    let f_hi = 10.0f64;
    let bins = 200usize;
    let mut powers = Vec::with_capacity(bins);
    for b in 0..bins {
        let frac = b as f64 / (bins - 1) as f64;
        let f = f_lo * (f_hi / f_lo).powf(frac);
        let w = 2.0 * std::f64::consts::PI * f / sr;
        let mut re = 0.0;
        let mut im = 0.0;
        for (i, &v) in velocity.iter().enumerate() {
            let a = w * i as f64;
            let x = v - mean;
            re += x * a.cos();
            im -= x * a.sin();
        }
        let p = re * re + im * im;
        powers.push(p);
        if p > best_p {
            best_p = p;
            best_f = f;
        }
    }
    if best_f <= 0.0 || best_p <= 0.0 {
        return 0.0;
    }
    // Parabolic interpolation in log-frequency around the peak bin.
    let idx = powers
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.partial_cmp(b.1).unwrap_or(std::cmp::Ordering::Equal))
        .map(|(i, _)| i)
        .unwrap_or(0);
    let mut f_peak = best_f;
    if idx > 0 && idx + 1 < bins {
        let y0 = powers[idx - 1].ln();
        let y1 = powers[idx].ln();
        let y2 = powers[idx + 1].ln();
        let denom = y0 - 2.0 * y1 + y2;
        if denom.abs() > 1e-12 {
            let delta = 0.5 * (y0 - y2) / denom;
            let step = (f_hi / f_lo).powf(1.0 / (bins - 1) as f64);
            let frac_peak = (idx as f64 + delta) / (bins - 1) as f64;
            f_peak = f_lo * (f_hi / f_lo).powf(frac_peak);
            let _ = step;
        }
    }
    1.0 / f_peak.clamp(0.05, 20.0)
}

fn covariance3(e: &[f64], n: &[f64], z: &[f64]) -> [[f64; 3]; 3] {
    let m = e.len();
    let mut c = [[0.0f64; 3]; 3];
    if m == 0 {
        return c;
    }
    let me = e.iter().sum::<f64>() / m as f64;
    let mn = n.iter().sum::<f64>() / m as f64;
    let mz = z.iter().sum::<f64>() / m as f64;
    for i in 0..m {
        let v = [e[i] - me, n[i] - mn, z[i] - mz];
        for r in 0..3 {
            for k in 0..3 {
                c[r][k] += v[r] * v[k];
            }
        }
    }
    for r in 0..3 {
        for k in 0..3 {
            c[r][k] /= m as f64;
        }
    }
    c
}

fn mat_vec(a: &[[f64; 3]; 3], v: [f64; 3]) -> [f64; 3] {
    [
        a[0][0] * v[0] + a[0][1] * v[1] + a[0][2] * v[2],
        a[1][0] * v[0] + a[1][1] * v[1] + a[1][2] * v[2],
        a[2][0] * v[0] + a[2][1] * v[1] + a[2][2] * v[2],
    ]
}

fn norm3(v: [f64; 3]) -> f64 {
    (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt()
}

fn normalize3(v: [f64; 3]) -> [f64; 3] {
    let n = norm3(v);
    if n <= 1e-30 {
        [0.0, 0.0, 1.0]
    } else {
        [v[0] / n, v[1] / n, v[2] / n]
    }
}

fn power_iter(a: &[[f64; 3]; 3], seed: [f64; 3], iters: usize) -> ([f64; 3], f64) {
    let mut v = normalize3(seed);
    for _ in 0..iters {
        let w = normalize3(mat_vec(a, v));
        if norm3(w) < 1e-30 {
            break;
        }
        v = w;
    }
    let av = mat_vec(a, v);
    let lambda = v[0] * av[0] + v[1] * av[1] + v[2] * av[2];
    (v, lambda)
}

/// 3-component polarization of the first `p_len` samples: principal direction,
/// back-azimuth, incidence, rectilinearity and H/V ratio.
fn polarization(e: &[f64], n: &[f64], z: &[f64], sr: f64) -> (f64, f64, f64, f64, f64) {
    let m = e.len();
    if m < 4 {
        return (0.0, 0.0, 0.0, 0.0, 0.0);
    }
    let p_len = ((1.5 * sr) as usize).clamp(4, m);
    let es = &e[..p_len];
    let ns = &n[..p_len];
    let zs = &z[..p_len];
    let c = covariance3(es, ns, zs);
    let (mut v, lambda1) = power_iter(&c, [0.5, 0.5, 0.5], 60);
    if lambda1 <= 1e-30 {
        return (0.0, 0.0, 0.0, 0.0, 0.0);
    }
    // Sign: the initial P motion (first 0.1 s) is the propagation direction
    // for an up-going compressional arrival. If the principal axis opposes it,
    // flip so +v points away from the source (ground moves away from source).
    let fm_n = ((0.10 * sr) as usize).clamp(1, p_len);
    let fm = [
        es[..fm_n].iter().sum::<f64>() / fm_n as f64,
        ns[..fm_n].iter().sum::<f64>() / fm_n as f64,
        zs[..fm_n].iter().sum::<f64>() / fm_n as f64,
    ];
    if v[0] * fm[0] + v[1] * fm[1] + v[2] * fm[2] < 0.0 {
        v = [-v[0], -v[1], -v[2]];
    }
    // Deflate for the second eigenvalue: rectilinearity = 1 - l2/l1.
    let mut c2 = c;
    for r in 0..3 {
        for k in 0..3 {
            c2[r][k] -= lambda1 * v[r] * v[k];
        }
    }
    let (_, lambda2) = power_iter(&c2, [1.0, -1.0, 0.25], 60);
    let rect = (1.0 - (lambda2.max(0.0) / lambda1.max(1e-30))).clamp(0.0, 1.0);
    let incidence = (v[2].abs().clamp(0.0, 1.0)).acos().to_degrees();
    let h = (v[0] * v[0] + v[1] * v[1]).sqrt();
    let h_v_ratio = if v[2].abs() > 1e-9 { h / v[2].abs() } else { f64::INFINITY };
    // v points in the direction of ground motion (away from source), so the
    // direction from the station back to the source is -v.
    let back_az = (-v[0]).atan2(-v[1]).to_degrees().rem_euclid(360.0);
    let _ = m;
    (back_az, incidence, rect, h_v_ratio, v[2])
}

/// Extract features from the high-passed 3-component window.
pub fn extract_features(z: &[f64], n: &[f64], e: &[f64], sr: f64, noise_lta: f64) -> WindowFeatures {
    let m = z.len().min(n.len()).min(e.len());
    let z = &z[..m];
    let n = &n[..m];
    let e = &e[..m];
    if m < 10 {
        return WindowFeatures {
            pga_gal: 0.0,
            pgv_cm_s: 0.0,
            pd_cm: 0.0,
            tau_c_s: 0.0,
            tau_p_s: 0.0,
            snr: 0.0,
            snr_db: 0.0,
            arias_intensity_m_s: 0.0,
            cav_cm_s: 0.0,
            back_azimuth_deg: 0.0,
            back_azimuth_opposite_deg: 180.0,
            rectilinearity: 0.0,
            incidence_deg: 0.0,
            h_v_ratio: 0.0,
        };
    }
    let v = integrate(z, sr);
    let d = integrate(&v, sr);
    let pd_cm = d.iter().fold(0.0f64, |a, &x| a.max(x.abs())) * 100.0;
    let pgv_cm_s = v.iter().fold(0.0f64, |a, &x| a.max(x.abs())) * 100.0;
    let pga_max = (0..m)
        .map(|i| (z[i] * z[i] + n[i] * n[i] + e[i] * e[i]).sqrt())
        .fold(0.0f64, |a, x| a.max(x));
    let pga_gal = pga_max * 100.0;
    let sum_v2: f64 = v.iter().map(|x| x * x).sum();
    let sum_a2: f64 = z.iter().map(|x| x * x).sum();
    let tau_c_s = if sum_a2 > 1e-30 {
        2.0 * std::f64::consts::PI * (sum_v2 / sum_a2).sqrt()
    } else {
        0.0
    };
    let tau_p_s = predominant_period(&v, sr);
    let noise = if noise_lta > 1e-12 { noise_lta } else { 1e-12 };
    let snr = pga_max / noise;
    let snr_db = if snr > 0.0 { 20.0 * snr.log10() } else { 0.0 };
    let dt = 1.0 / sr;
    let arias_intensity_m_s = std::f64::consts::PI / (2.0 * G0) * sum_a2 * dt;
    let cav_cm_s: f64 = z.iter().map(|x| x.abs() * dt).sum::<f64>() * 100.0;
    let (mut back_az, incidence, rect, h_v, _vz) = polarization(e, n, z, sr);
    if !back_az.is_finite() {
        back_az = 0.0;
    }
    let opposite = (back_az + 180.0).rem_euclid(360.0);
    WindowFeatures {
        pga_gal,
        pgv_cm_s,
        pd_cm,
        tau_c_s,
        tau_p_s,
        snr,
        snr_db,
        arias_intensity_m_s,
        cav_cm_s,
        back_azimuth_deg: back_az,
        back_azimuth_opposite_deg: opposite,
        rectilinearity: rect,
        incidence_deg: incidence,
        h_v_ratio: h_v,
    }
}

/// AIC picker on the vertical trace inside `combined` around `trigger_idx`.
pub fn aic_pick(combined_z: &[f64], trigger_idx: usize, sr: f64) -> usize {
    let n = combined_z.len();
    if n < 8 {
        return trigger_idx.min(n.saturating_sub(1));
    }
    let half = (1.0 * sr) as usize;
    let lo = trigger_idx.saturating_sub(half).max(2);
    let hi = (trigger_idx + half).min(n - 1);
    if hi <= lo + 2 {
        return trigger_idx.min(n - 1);
    }
    // Compute AIC(k) = k*ln(var(left)) + (N-k-1)*ln(var(right)) over [lo, hi].
    // Prefix sums keep the scan O(N) for the window.
    let total = hi - lo;
    let seg: Vec<f64> = combined_z[lo..hi].to_vec();
    let mut best_k = 0usize;
    let mut best_aic = f64::INFINITY;
    let mut pref = vec![0.0f64; total + 1];
    let mut pref2 = vec![0.0f64; total + 1];
    for i in 0..total {
        pref[i + 1] = pref[i] + seg[i];
        pref2[i + 1] = pref2[i] + seg[i] * seg[i];
    }
    let variance = |s: f64, s2: f64, len: usize| -> f64 {
        if len == 0 {
            return 0.0;
        }
        let mean = s / len as f64;
        (s2 / len as f64 - mean * mean).max(1e-18)
    };
    for k in 1..total {
        let v1 = variance(pref[k], pref2[k], k);
        let v2 = variance(pref[total] - pref[k], pref2[total] - pref2[k], total - k);
        let aic = k as f64 * v1.ln() + (total - k) as f64 * v2.ln();
        if aic < best_aic {
            best_aic = aic;
            best_k = k;
        }
    }
    lo + best_k
}

/// Turn window features into a full EEW estimate.
pub fn infer_source(features: &WindowFeatures, cfg: &EewConfig, sr: f64, latency_s: f64, pick_ms: f64, trigger_ms: f64) -> EewEstimate {
    let pga = features.pga_gal.max(1e-9);
    let tau_c = features.tau_c_s.max(1e-6);
    let mag_raw = cfg.tau_a * tau_c.log10() + cfg.tau_b + cfg.magnitude_bias;
    let magnitude = mag_raw.clamp(cfg.mag_min, cfg.mag_max);
    let pga_adjusted = pga * 10f64.powf(cfg.pga_log10_bias);
    let hypo = invert_pga_distance_km(magnitude, pga_adjusted)
        .map(|r| (r * cfg.distance_scale).clamp(1.0, 1000.0))
        .unwrap_or(0.0);
    let depth = cfg.depth_assumed_km;
    let epi = if hypo > depth {
        (hypo * hypo - depth * depth).sqrt()
    } else {
        0.0
    };
    let distance_sigma_km = (cfg.distance_sigma_frac * hypo).max(cfg.distance_sigma_floor_km);
    let (ep_lat, ep_lon) = match &cfg.station {
        Some(s) => {
            let (la, lo) = destination(s.latitude, s.longitude, features.back_azimuth_deg, epi);
            (Some(la), Some(lo))
        }
        None => (None, None),
    };
    let shindo = 2.0 * pga.log10() + 0.7;
    let mmi = intensity_float_to_mmi(shindo);
    let threat = if features.pd_cm >= 1.0 {
        "fuerte"
    } else if features.pd_cm >= 0.2 {
        "moderado"
    } else {
        "leve"
    };
    let snr_weight = features.snr / (features.snr + 10.0);
    let confidence = (snr_weight * (0.5 + 0.5 * features.rectilinearity) * (1.0 - (-features.pd_cm / 0.1).exp()))
        .clamp(0.0, 1.0);
    let ambiguous = features.rectilinearity < 0.45 || features.incidence_deg < 8.0;
    let _ = estimate_shaking; // relationship documented; used by tests
    EewEstimate {
        detected: true,
        method: "onsite-eew-single-station".to_string(),
        model_ref: "vrem-eew-e3ws-physics@2".to_string(),
        station_id: cfg.station.as_ref().and_then(|s| s.id.clone()),
        sample_rate_hz: sr,
        window_s: cfg.window_s,
        latency_s,
        pick_ms,
        trigger_ms,
        pga_gal: features.pga_gal,
        pgv_cm_s: features.pgv_cm_s,
        pd_cm: features.pd_cm,
        tau_c_s: features.tau_c_s,
        tau_p_s: features.tau_p_s,
        snr: features.snr,
        snr_db: features.snr_db,
        arias_intensity_m_s: features.arias_intensity_m_s,
        cav_cm_s: features.cav_cm_s,
        back_azimuth_deg: features.back_azimuth_deg,
        back_azimuth_opposite_deg: features.back_azimuth_opposite_deg,
        back_azimuth_ambiguous: ambiguous,
        rectilinearity: features.rectilinearity,
        incidence_deg: features.incidence_deg,
        magnitude,
        magnitude_sigma: cfg.magnitude_sigma,
        magnitude_uncalibrated: true,
        magnitude_method: format!(
            "tau_c regression: M = {:.2} * log10(tau_c) + {:.2}",
            cfg.tau_a, cfg.tau_b
        ),
        depth_km: depth,
        depth_assumed: true,
        hypocentral_distance_km: hypo,
        epicentral_distance_km: epi,
        distance_sigma_km,
        epicenter_latitude: ep_lat,
        epicenter_longitude: ep_lon,
        shindo_at_station: shindo,
        mmi_at_station: mmi,
        threat: threat.to_string(),
        confidence,
        calibration: format!(
            "regional-pgv-k={:.6}; pga-log10-bias={:.3}; distance-scale={:.3}; single-station depth assumed {:.1} km",
            crate::attenuation::VE_PGV_REGIONAL_K_DEX, cfg.pga_log10_bias, cfg.distance_scale, depth
        ),
        note: "Single-station estimate: magnitude is the uncalibrated tau_c regression; depth is assumed; back-azimuth carries a 180-degree ambiguity reported alongside its preferred solution. Not an authoritative alert.".to_string(),
    }
}

/// Streaming picker. Feed chunks as they arrive; poll finished estimates.
pub struct EewPicker {
    cfg: EewConfig,
    sr: f64,
    hp_alpha: f64,
    // per component: previous raw input and previous high-pass output
    hp_x: [f64; 3],
    hp_y: [f64; 3],
    hp_first: bool,
    sta: f64,
    lta: f64,
    n_samples: usize,
    triggered: bool,
    collecting: Vec<[f64; 3]>,
    pre: Vec<[f64; 3]>,
    pre_cap: usize,
    trigger_time_ms: f64,
    refractory_until_ms: f64,
    lta_at_trigger: f64,
    queued: std::collections::VecDeque<EewEstimate>,
    pub detections_total: u64,
}

impl EewPicker {
    pub fn new(cfg: EewConfig, sr: f64) -> Self {
        let sr = if sr > 0.0 { sr } else { 100.0 };
        let pre_cap = ((sr * 2.0) as usize).max(32);
        Self {
            hp_alpha: highpass_alpha(sr, cfg.hp_hz),
            cfg,
            sr,
            hp_x: [0.0; 3],
            hp_y: [0.0; 3],
            hp_first: true,
            sta: 0.0,
            lta: 0.0,
            n_samples: 0,
            triggered: false,
            collecting: Vec::new(),
            pre: Vec::with_capacity(pre_cap),
            pre_cap,
            trigger_time_ms: 0.0,
            refractory_until_ms: 0.0,
            lta_at_trigger: 0.0,
            queued: std::collections::VecDeque::new(),
            detections_total: 0,
        }
    }

    pub fn config(&self) -> &EewConfig {
        &self.cfg
    }

    pub fn poll(&mut self) -> Option<EewEstimate> {
        self.queued.pop_front()
    }

    pub fn feed(&mut self, z: &[f64], n: &[f64], e: &[f64], sr: f64, t_last_ms: f64) -> &[EewEstimate] {
        // (returned slice is not used by streaming callers; look at queue)
        let m = z.len().min(n.len()).min(e.len());
        if m == 0 {
            return &[];
        }
        if (sr - self.sr).abs() > 1e-9 && sr > 0.0 {
            self.sr = sr;
            self.hp_alpha = highpass_alpha(self.sr, self.cfg.hp_hz);
            self.pre_cap = ((self.sr * 2.0) as usize).max(32);
        }
        let sr = self.sr;
        let nsta = (self.cfg.sta_s * sr).max(1.0);
        let nlta = (self.cfg.lta_s * sr).max(1.0);
        let win_n = ((self.cfg.window_s * sr) as usize).max(10);
        let collect_n = win_n + ((0.25 * sr) as usize).max(4);
        let mut t = t_last_ms - (m as f64 - 1.0) * 1000.0 / sr;
        let dt_ms = 1000.0 / sr;
        for i in 0..m {
            let raw = [e[i], n[i], z[i]];
            let mut hp = [0.0f64; 3];
            if self.hp_first {
                self.hp_x = raw;
                self.hp_y = [0.0; 3];
                self.hp_first = false;
            } else {
                for c in 0..3 {
                    let y = self.hp_alpha * (self.hp_y[c] + raw[c] - self.hp_x[c]);
                    self.hp_x[c] = raw[c];
                    self.hp_y[c] = y;
                    hp[c] = y;
                }
            }
            let cf = hp[2].abs();
            self.sta += (cf - self.sta) / nsta;
            self.lta += (cf - self.lta) / nlta;
            self.n_samples += 1;

            if self.triggered {
                self.collecting.push(hp);
                if self.collecting.len() >= collect_n {
                    self.finalize(t);
                }
            } else {
                let armed = self.n_samples as f64 >= nlta
                    && t >= self.refractory_until_ms
                    && self.lta > 0.0
                    && self.sta > self.cfg.min_sta
                    && self.sta / self.lta >= self.cfg.trigger_ratio;
                if armed {
                    self.triggered = true;
                    self.trigger_time_ms = t;
                    self.lta_at_trigger = self.lta;
                    self.collecting.clear();
                    self.collecting.push(hp);
                } else {
                    if self.pre.len() >= self.pre_cap {
                        self.pre.remove(0);
                    }
                    self.pre.push(hp);
                }
            }
            t += dt_ms;
        }
        &[]
    }

    fn finalize(&mut self, final_t_ms: f64) {
        let pre_len = self.pre.len();
        let mut combined: Vec<[f64; 3]> = Vec::with_capacity(pre_len + self.collecting.len());
        combined.extend_from_slice(&self.pre);
        combined.extend_from_slice(&self.collecting);
        let trig_idx = pre_len.min(combined.len().saturating_sub(1));
        let z_all: Vec<f64> = combined.iter().map(|s| s[2]).collect();
        let pick_idx = aic_pick(&z_all, trig_idx, self.sr);
        let win_n = ((self.cfg.window_s * self.sr) as usize).max(10);
        let end = (pick_idx + win_n).min(combined.len());
        let mut zs = Vec::with_capacity(win_n);
        let mut ns = Vec::with_capacity(win_n);
        let mut es = Vec::with_capacity(win_n);
        for s in &combined[pick_idx..end] {
            es.push(s[0]);
            ns.push(s[1]);
            zs.push(s[2]);
        }
        while zs.len() < win_n {
            zs.push(0.0);
            ns.push(0.0);
            es.push(0.0);
        }
        let features = extract_features(&zs, &ns, &es, self.sr, self.lta_at_trigger);
        let pick_ms = self.trigger_time_ms - (trig_idx as f64 - pick_idx as f64) * 1000.0 / self.sr;
        let latency_s = (final_t_ms - self.trigger_time_ms) / 1000.0;
        self.collecting.clear();
        self.pre.clear();
        self.triggered = false;
        self.refractory_until_ms = self.trigger_time_ms + self.cfg.refractory_s * 1000.0;
        if features.pd_cm < self.cfg.min_pd_cm {
            return;
        }
        let est = infer_source(
            &features,
            &self.cfg,
            self.sr,
            latency_s,
            pick_ms,
            self.trigger_time_ms,
        );
        self.detections_total += 1;
        self.queued.push_back(est);
    }

    pub fn reset(&mut self) {
        self.hp_first = true;
        self.hp_x = [0.0; 3];
        self.hp_y = [0.0; 3];
        self.sta = 0.0;
        self.lta = 0.0;
        self.n_samples = 0;
        self.triggered = false;
        self.collecting.clear();
        self.pre.clear();
        self.queued.clear();
    }
}

/// Convenience one-shot analysis of a 3-component record that includes
/// pre-event noise (>= lta_s by default so the LTA settles honestly).
pub fn analyze_waveform(
    z: &[f64],
    n: &[f64],
    e: &[f64],
    sr: f64,
    cfg: EewConfig,
) -> Option<EewEstimate> {
    let m = z.len().min(n.len()).min(e.len());
    if m == 0 {
        return None;
    }
    let mut picker = EewPicker::new(cfg, sr);
    let t_last_ms = m as f64 * 1000.0 / sr;
    picker.feed(&z[..m], &n[..m], &e[..m], sr, t_last_ms);
    picker.poll()
}

/// Forced-pick analysis for the VREM-Proxy E3WS sidecar contract. The proxy
/// already knows the phone-node P time, so no STA/LTA warm-up is required:
/// take `window_s` of 3-component acceleration from `pick_s` and run the same
/// feature extractor and source inference as `analyze_waveform`.
pub fn analyze_from_pick(
    z: &[f64],
    n: &[f64],
    e: &[f64],
    sr: f64,
    pick_s: f64,
    cfg: EewConfig,
) -> Option<EewEstimate> {
    if !(sr > 0.0 && sr.is_finite() && pick_s.is_finite() && pick_s >= 0.0) {
        return None;
    }
    let m = z.len().min(n.len()).min(e.len());
    if m < 10 {
        return None;
    }
    let pick_idx = ((pick_s * sr).round() as usize).min(m - 1);
    let win_n = ((cfg.window_s * sr) as usize).max(10);
    let end = (pick_idx + win_n).min(m);
    let mut zs = z[pick_idx..end].to_vec();
    let mut ns = n[pick_idx..end].to_vec();
    let mut es = e[pick_idx..end].to_vec();
    while zs.len() < win_n {
        zs.push(0.0);
        ns.push(0.0);
        es.push(0.0);
    }
    let pre = pick_idx.max(1);
    let noise_lta = z[..pre].iter().map(|x| x.abs()).sum::<f64>() / pre as f64;
    let features = extract_features(&zs, &ns, &es, sr, noise_lta);
    let pick_ms = pick_idx as f64 * 1000.0 / sr;
    Some(infer_source(&features, &cfg, sr, 0.0, pick_ms, pick_ms))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eew_synth::{lcg, synthetic_p};

    #[test]
    fn extract_features_recovers_tau_c_and_pd() {
        let sr = 100.0;
        let (z, n, e) = synthetic_p(5.0, 50.0, 120.0, 50.0, sr, 1e-5, 0.0, 42);
        let cfg = EewConfig::default();
        let est = analyze_waveform(&z, &n, &e, sr, cfg).expect("synthetic event must trigger");
        assert!(est.detected);
        assert!(est.pga_gal > 0.0);
        assert!(est.magnitude >= 2.0 && est.magnitude <= 7.5);
        assert_eq!(est.magnitude_uncalibrated, true);
        assert_eq!(est.depth_assumed, true);
        // Polarization axis should recover the injected back-azimuth within a
        // few degrees (synthetic radial P wave, zero transverse signal).
        let diff = ((est.back_azimuth_deg - 120.0 + 540.0) % 360.0) - 180.0;
        assert!(diff.abs() < 5.0, "azimuth={} diff={diff}", est.back_azimuth_deg);
    }

    #[test]
    fn forced_pick_matches_the_source_estimate() {
        let sr = 100.0;
        let (z, n, e) = synthetic_p(5.5, 60.0, 120.0, 45.0, sr, 2e-5, 0.0, 17);
        let cfg = EewConfig::default();
        let est = analyze_from_pick(&z, &n, &e, sr, 35.0, cfg).expect("estimate");
        assert!((est.magnitude - 5.5).abs() < 0.35, "M={}", est.magnitude);
        assert!((est.hypocentral_distance_km - 60.0).abs() < 8.0, "R={}", est.hypocentral_distance_km);
        let diff = ((est.back_azimuth_deg - 120.0 + 540.0) % 360.0) - 180.0;
        assert!(diff.abs() < 5.0, "azimuth={}", est.back_azimuth_deg);
        assert!(est.epicentral_distance_km > 0.0);
    }

    #[test]
    fn noise_alone_does_not_trigger() {
        let sr = 100.0;
        let mut s = 7u64;
        let n_samples = (40.0 * sr) as usize;
        let z: Vec<f64> = (0..n_samples).map(|_| 1e-5 * lcg(&mut s)).collect();
        let n: Vec<f64> = (0..n_samples).map(|_| 1e-5 * lcg(&mut s)).collect();
        let e: Vec<f64> = (0..n_samples).map(|_| 1e-5 * lcg(&mut s)).collect();
        let out = analyze_waveform(&z, &n, &e, sr, EewConfig::default());
        assert!(out.is_none());
    }

    #[test]
    fn single_station_accuracy_on_synthetic_grid() {
        // Hold-out style grid across magnitude, distance and azimuth with a
        // 10 % tau_c jitter and ambient noise. The alert-relevant tolerance is
        // |dM| <= 0.5 and hypocentral distance within 40 %.
        let sr = 50.0; // modest sampling rate still covers 1-8 Hz P band
        let mut total = 0usize;
        let mut ok_mag = 0usize;
        let mut ok_mag_alert = 0usize;
        let mut ok_dist = 0usize;
        let mut ok_both = 0usize;
        let mut ok_alert = 0usize;
        let mut sum_abs_m = 0.0f64;
        let mut sum_abs_az = 0.0f64;
        let mut sum_abs_rel_r = 0.0f64;
        let mut seed = 11u64;
        for mi in 0..6 {
            let mag = 3.5 + mi as f64 * 0.75; // 3.5 .. 7.25
            for &dist in &[25.0, 50.0, 100.0, 150.0] {
                for ai in 0..3 {
                    let az = 25.0 + ai as f64 * 115.0 + mi as f64 * 7.0;
                    let inc = 35.0 + (mi as f64 * 5.0) % 25.0;
                    let jitter = ((lcg(&mut seed) * 0.10) + 0.02).clamp(-0.12, 0.12);
                    let noise = 5e-5;
                    let (z, n, e) = synthetic_p(mag, dist, az, inc, sr, noise, jitter, seed);
                    seed = seed.wrapping_add(97);
                    let mut cfg = EewConfig::default();
                    cfg.min_pd_cm = 1e-4; // detect the whole synthetic grid
                    cfg.station = Some(StationInfo {
                        id: Some("BENCH".into()),
                        latitude: 10.5,
                        longitude: -66.9,
                    });
                    total += 1;
                    if let Some(est) = analyze_waveform(&z, &n, &e, sr, cfg) {
                        let dm = (est.magnitude - mag).abs();
                        let daz = ((est.back_azimuth_deg - az + 540.0) % 360.0) - 180.0;
                        let dr = (est.hypocentral_distance_km - dist).abs() / dist;
                        // E3WS's 3 s magnitude saturates above M6.5: the
                        // operational claim is that such an event still reads
                        // at or above the major-alert threshold (>= 6.4).
                        let mag_alert_ok =
                            dm <= 0.5 || (mag > 6.5 && est.magnitude >= 6.4);
                        sum_abs_m += dm;
                        sum_abs_az += daz.abs();
                        sum_abs_rel_r += dr;
                        if dm <= 0.5 {
                            ok_mag += 1;
                        }
                        if mag_alert_ok {
                            ok_mag_alert += 1;
                        }
                        if dr <= 0.4 {
                            ok_dist += 1;
                        }
                        if dm <= 0.5 && dr <= 0.4 && daz.abs() <= 30.0 {
                            ok_both += 1;
                        }
                        if mag_alert_ok && dr <= 0.4 && daz.abs() <= 30.0 {
                            ok_alert += 1;
                        }
                    }
                }
            }
        }
        let acc = ok_alert as f64 / total.max(1) as f64;
        eprintln!(
            "eew synthetic grid: total={total} mag_ok={ok_mag} mag_alert_ok={ok_mag_alert} dist_ok={ok_dist} strict={ok_both} alert_accuracy={ok_alert} ({:.1}%) MAE_M={:.3} MAE_AZ={:.1} deg MAE_rel_R={:.3}",
            acc * 100.0,
            sum_abs_m / total.max(1) as f64,
            sum_abs_az / total.max(1) as f64,
            sum_abs_rel_r / total.max(1) as f64
        );
        assert!(
            acc >= 0.95,
            "synthetic alert accuracy {:.1}% below 95% floor",
            acc * 100.0
        );
    }
}
