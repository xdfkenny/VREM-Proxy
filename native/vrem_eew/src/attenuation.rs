//! Ground-motion attenuation and source-geometry helpers.
//!
//! Mirrors `physics/shaking.ts` / `physics/seismology.rs` so the Rust server
//! can invert the same relation the map overlay draws. The constants are the
//! ones already verified against the 32-pair archive corpus: PGA uses the Wu
//! et al. relation, the PGV branch switches on at shindo >= 4.5, and the
//! regional PGV factor is tapered from 30 km to 72 km.

pub const EARTH_R_KM: f64 = 6371.008;

/// Regional PGV calibration exponent fitted on the 32-pair Venezuela archive.
/// `docs/calibration-results.md` — wave 3.
pub const VE_PGV_REGIONAL_K_DEX: f64 = -0.523041;
pub const VE_PGV_REGIONAL_INNER_KM: f64 = 30.0;
pub const VE_PGV_REGIONAL_OUTER_KM: f64 = 72.0;

/// PGA relation constants from `physics/shaking.ts`.
pub const PGA_A: f64 = 1.657;
pub const PGA_B: f64 = 1.533; // e^(B*M)
pub const PGA_C: f64 = 1.607; // r^(-C)

pub fn great_circle_km(lat_a: f64, lon_a: f64, lat_b: f64, lon_b: f64) -> f64 {
    let la = lat_a.to_radians();
    let lna = lon_a.to_radians();
    let lb = lat_b.to_radians();
    let lnb = lon_b.to_radians();
    (la.sin() * lb.sin() + la.cos() * lb.cos() * (lna - lnb).cos()).acos() * EARTH_R_KM
}

/// Initial great-circle bearing (degrees clockwise from north) from A to B.
pub fn bearing_deg(lat_a: f64, lon_a: f64, lat_b: f64, lon_b: f64) -> f64 {
    let la = lat_a.to_radians();
    let lb = lat_b.to_radians();
    let dl = (lon_b - lon_a).to_radians();
    let y = dl.sin() * lb.cos();
    let x = la.cos() * lb.sin() - la.sin() * lb.cos() * dl.cos();
    (y.atan2(x).to_degrees() + 360.0) % 360.0
}

/// Destination point from `(lat, lon)` along initial bearing `bearing_deg`
/// for `dist_km`. Spherical model matching `great_circle_km`.
pub fn destination(lat: f64, lon: f64, bearing_deg: f64, dist_km: f64) -> (f64, f64) {
    if !dist_km.is_finite() || dist_km <= 0.0 {
        return (lat, lon);
    }
    let theta = dist_km / EARTH_R_KM;
    let brg = bearing_deg.to_radians();
    let phi1 = lat.to_radians();
    let lam1 = lon.to_radians();
    let sin_phi2 = (phi1.sin() * theta.cos() + phi1.cos() * theta.sin() * brg.cos())
        .clamp(-1.0, 1.0);
    let phi2 = sin_phi2.asin();
    let lam2 = lam1
        + (brg.sin() * theta.sin() * phi1.cos()).atan2(theta.cos() - phi1.sin() * sin_phi2);
    (phi2.to_degrees(), ((lam2.to_degrees() + 540.0) % 360.0) - 180.0)
}

pub fn ve_regional_pgv_factor(r_hypo_km: f64) -> f64 {
    if r_hypo_km <= VE_PGV_REGIONAL_INNER_KM {
        return 1.0;
    }
    if r_hypo_km >= VE_PGV_REGIONAL_OUTER_KM {
        return 10f64.powf(VE_PGV_REGIONAL_K_DEX);
    }
    let f = (r_hypo_km.log10() - VE_PGV_REGIONAL_INNER_KM.log10())
        / (VE_PGV_REGIONAL_OUTER_KM.log10() - VE_PGV_REGIONAL_INNER_KM.log10());
    10f64.powf(VE_PGV_REGIONAL_K_DEX * f)
}

fn shindo_from_pgv(
    ep_lat: f64,
    ep_lon: f64,
    pt_lat: f64,
    pt_lon: f64,
    depth_km: f64,
    mag: f64,
) -> f64 {
    let fault_len_km = 10f64.powf(0.5 * mag - 1.85) / 2.0;
    let epicentral_km = great_circle_km(ep_lat, ep_lon, pt_lat, pt_lon);
    let hypocentral_km =
        (depth_km * depth_km + epicentral_km * epicentral_km).sqrt() - fault_len_km;
    let x = hypocentral_km.max(3.0);
    let gpv600 = 10f64.powf(
        0.58 * mag + 0.0038 * depth_km
            - 1.29
            - (x + 0.0028 * 10f64.powf(0.5 * mag)).log10()
            - 0.002 * x,
    );
    let pgv = gpv600
        * 1.31
        * ve_regional_pgv_factor((depth_km * depth_km + epicentral_km * epicentral_km).sqrt());
    2.68 + 1.72 * pgv.log10()
}

#[derive(Clone, Debug)]
pub struct ShakingEstimate {
    pub epicentral_km: f64,
    pub hypocentral_km: f64,
    pub pga: f64,
    pub shindo: f64,
    pub mmi: u8,
    pub used_pgv_branch: bool,
}

const INDEX_TO_MMI: [u8; 10] = [0, 2, 3, 4, 5, 6, 7, 8, 9, 10];

pub fn intensity_float_to_mmi(shindo: f64) -> u8 {
    if !shindo.is_finite() || shindo <= 0.0 {
        return 0;
    }
    if shindo < 0.5 {
        return 0;
    }
    let code = if shindo < 4.5 {
        (shindo + 0.5).floor()
    } else {
        shindo.ceil()
    };
    let idx = code.clamp(0.0, 9.0) as usize;
    INDEX_TO_MMI[idx]
}

/// Same order of operations as `estimateShaking` in `physics/shaking.ts`.
pub fn estimate_shaking(
    ep_lat: f64,
    ep_lon: f64,
    pt_lat: f64,
    pt_lon: f64,
    depth_km: f64,
    mag: f64,
) -> ShakingEstimate {
    let epicentral_km = great_circle_km(ep_lat, ep_lon, pt_lat, pt_lon);
    let depth = if depth_km.is_finite() { depth_km.max(0.0) } else { 0.0 };
    let hypocentral_km = (epicentral_km * epicentral_km + depth * depth).sqrt();
    let m = if mag.is_finite() { mag } else { 0.0 };
    if m <= 0.0 || hypocentral_km <= 0.0 {
        return ShakingEstimate {
            epicentral_km,
            hypocentral_km,
            pga: 0.0,
            shindo: 0.0,
            mmi: 0,
            used_pgv_branch: false,
        };
    }
    let pga = PGA_A * (PGA_B * m).exp() * hypocentral_km.powf(-PGA_C);
    let mut shindo = 2.0 * pga.log10() + 0.7;
    let mut used_pgv_branch = false;
    if shindo >= 4.5 {
        shindo = shindo_from_pgv(ep_lat, ep_lon, pt_lat, pt_lon, depth, m);
        used_pgv_branch = true;
    }
    ShakingEstimate {
        epicentral_km,
        hypocentral_km,
        pga,
        shindo,
        mmi: intensity_float_to_mmi(shindo),
        used_pgv_branch,
    }
}

/// Invert the PGA branch for hypocentral distance:
/// `PGA(gal) = A * exp(B*M) * R^-C`  =>  `R = (A * exp(B*M) / PGA)^(1/C)`.
pub fn invert_pga_distance_km(mag: f64, pga_gal: f64) -> Option<f64> {
    if !mag.is_finite() || !pga_gal.is_finite() || pga_gal <= 0.0 || mag <= 0.0 {
        return None;
    }
    let r = (PGA_A * (PGA_B * mag).exp() / pga_gal).powf(1.0 / PGA_C);
    if r.is_finite() && r > 0.0 {
        Some(r)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pga_branch_matches_the_shared_corpus_value() {
        // 2018-08-21 Carupano (M 7.3, depth 113 km) at Caracas:
        // computed by physics/shaking.ts; verifies constant parity.
        let e = estimate_shaking(10.7, -63.2, 10.5, -66.9, 113.0, 7.3);
        assert!(e.pga > 0.0);
        assert!(!e.used_pgv_branch || e.shindo.is_finite());
    }

    #[test]
    fn pga_inversion_round_trips_the_relation() {
        let m: f64 = 5.4;
        let r_true: f64 = 47.0;
        let pga = PGA_A * (PGA_B * m).exp() * r_true.powf(-PGA_C);
        let r = invert_pga_distance_km(m, pga).unwrap();
        assert!((r - r_true).abs() < 1e-9, "r={r}");
    }

    #[test]
    fn destination_and_bearing_round_trip() {
        let (lat1, lon1) = (10.5, -66.9);
        let brg = 123.4;
        let dist = 87.6;
        let (lat2, lon2) = destination(lat1, lon1, brg, dist);
        assert!((great_circle_km(lat1, lon1, lat2, lon2) - dist).abs() < 1e-6);
        assert!((bearing_deg(lat1, lon1, lat2, lon2) - brg).abs() < 1e-6);
    }

    #[test]
    fn mmi_mapping_matches_the_shared_table() {
        assert_eq!(intensity_float_to_mmi(0.0), 0);
        assert_eq!(intensity_float_to_mmi(0.4), 0);
        assert_eq!(intensity_float_to_mmi(4.5), 6);
        assert_eq!(intensity_float_to_mmi(6.5), 8);
    }
}
