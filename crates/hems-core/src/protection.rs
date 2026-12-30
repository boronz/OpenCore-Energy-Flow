//! Thermische beveiliging van de netaansluiting.
//!
//! Rust-port van `hems/core/protection.py`. Puur (geen I/O): de
//! tijd-stroomkarakteristiek van de hoofdbeveiliging.
//!
//! De curven zijn een conservatieve benadering van de IEC-karakteristieken:
//! * B/C/D (IEC 60898-1): thermisch 1,13 x In niet trippen binnen 1 uur,
//!   1,45 x In binnen 1 uur; magnetisch B 3-5 x In, C 5-10 x In, D 10-20 x In.
//! * gG (IEC 60269): 1,25 x In langdurig toegestaan, 1,6 x In binnen ongeveer
//!   een uur.

/// Tijd-stroomkarakteristiek als (stroomfactor, trip-tijd in s)-punten.
#[derive(Debug, Clone)]
pub struct Curve {
    pub name: &'static str,
    /// Aflopend in tijd: (I/In, seconden tot uiterste trippen).
    pub points: &'static [(f64, f64)],
    /// Magnetische ondergrens als factor van In.
    pub magnetic_factor: f64,
}

const THERMAL_B_C_D: &[(f64, f64)] = &[
    (1.13, 7200.0),
    (1.45, 3600.0),
    (1.6, 1200.0),
    (2.0, 120.0),
    (2.5, 60.0),
    (3.0, 30.0),
    (4.0, 10.0),
];

const GG_POINTS: &[(f64, f64)] = &[
    (1.25, 7200.0),
    (1.3, 5400.0),
    (1.45, 4200.0),
    (1.6, 3600.0),
    (2.0, 600.0),
    (2.5, 180.0),
    (3.0, 90.0),
    (4.0, 30.0),
    (5.0, 10.0),
    (6.0, 5.0),
];

pub fn curve(name: &str) -> &'static Curve {
    match name.trim() {
        "C" => &CURVE_C,
        "D" => &CURVE_D,
        "gG" => &CURVE_GG,
        _ => &CURVE_B,
    }
}

static CURVE_B: Curve = Curve { name: "B", points: THERMAL_B_C_D, magnetic_factor: 3.0 };
static CURVE_C: Curve = Curve { name: "C", points: THERMAL_B_C_D, magnetic_factor: 5.0 };
static CURVE_D: Curve = Curve { name: "D", points: THERMAL_B_C_D, magnetic_factor: 10.0 };
static CURVE_GG: Curve = Curve { name: "gG", points: GG_POINTS, magnetic_factor: 10.0 };

/// Derating van de beveiliging bij omgevingstemperatuur (referentie 30 °C).
const AMBIENT_DERATING: &[(f64, f64)] = &[
    (0.0, 1.12),
    (10.0, 1.08),
    (20.0, 1.06),
    (25.0, 1.03),
    (30.0, 1.00),
    (35.0, 0.96),
    (40.0, 0.91),
    (45.0, 0.85),
    (50.0, 0.78),
];

/// Correctiefactor voor de effectieve nominale stroom bij `ambient_c`.
pub fn ambient_factor(ambient_c: f64) -> f64 {
    let value = ambient_c;
    if value <= AMBIENT_DERATING[0].0 {
        return AMBIENT_DERATING[0].1;
    }
    if value >= AMBIENT_DERATING[AMBIENT_DERATING.len() - 1].0 {
        return AMBIENT_DERATING[AMBIENT_DERATING.len() - 1].1;
    }
    for pair in AMBIENT_DERATING.windows(2) {
        let (temp_a, factor_a) = pair[0];
        let (temp_b, factor_b) = pair[1];
        if temp_a <= value && value <= temp_b {
            let span = temp_b - temp_a;
            if span <= 0.0 {
                return factor_b;
            }
            let ratio = (value - temp_a) / span;
            return factor_a + (factor_b - factor_a) * ratio;
        }
    }
    1.0
}

/// Nominale stroom van de beveiliging, gecorrigeerd voor omgeving.
pub fn effective_nominal_a(fuse_a: f64, ambient_c: f64) -> f64 {
    (fuse_a * ambient_factor(ambient_c)).max(1.0)
}

/// Conservatieve tijd tot trippen bij een aanhoudende fasecurrent.
///
/// `None`: volgens de curve geen thermische trip. `Some(0.0): direct/magnetisch.
pub fn trip_time_s(fuse_a: f64, ambient_c: f64, curve_name: &str, current_phase_a: f64) -> Option<f64> {
    let nominal = effective_nominal_a(fuse_a, ambient_c);
    let factor = current_phase_a.max(0.0) / nominal;
    let points = curve(curve_name).points;
    if factor <= points[0].0 {
        return None;
    }
    if factor >= points[points.len() - 1].0 {
        return Some(0.0);
    }
    for pair in points.windows(2) {
        let (factor_a, time_a) = pair[0];
        let (factor_b, time_b) = pair[1];
        if factor_a <= factor && factor <= factor_b {
            let span = factor_b - factor_a;
            if span <= 0.0 {
                return Some(time_b);
            }
            let ratio = (factor - factor_a) / span;
            return Some(time_a + (time_b - time_a) * ratio);
        }
    }
    Some(0.0)
}

/// Fasecurrent waarbij de DLB begint bij te sturen (standaard fuse + 0,5 A).
pub fn dlb_start_a(fuse_a: f64, configured: Option<f64>) -> f64 {
    configured.map(|v| v.max(1.0)).unwrap_or_else(|| (fuse_a + 0.5).max(1.0))
}

/// Fasecurrent waarbij de noodafschakeling EV en batterij op 0 zet.
pub fn emergency_cutoff_a(fuse_a: f64, configured: Option<f64>) -> f64 {
    configured.map(|v| v.max(1.0)).unwrap_or_else(|| (fuse_a + 2.0).max(1.0))
}

/// Fasecurrent waaronder de noodafschakeling mag herstellen.
pub fn emergency_release_a(cutoff: f64, margin: f64) -> f64 {
    (cutoff - margin.max(0.0)).max(1.0)
}

/// Hoogste fasecurrent die volgens de curve `duration_s` mag aanhouden.
pub fn allowed_current_a(fuse_a: f64, ambient_c: f64, curve_name: &str, duration_s: f64) -> f64 {
    let nominal = effective_nominal_a(fuse_a, ambient_c);
    let points = curve(curve_name).points;
    if duration_s <= 0.0 {
        return nominal * points[points.len() - 1].0;
    }
    if duration_s >= points[0].1 {
        return nominal * points[0].0;
    }
    for pair in points.windows(2) {
        let (factor_a, time_a) = pair[0];
        let (factor_b, time_b) = pair[1];
        if time_b <= duration_s && duration_s <= time_a {
            let span = time_a - time_b;
            if span <= 0.0 {
                return nominal * factor_b;
            }
            let ratio = (duration_s - time_b) / span;
            return nominal * (factor_b + (factor_a - factor_b) * ratio);
        }
    }
    nominal * points[points.len() - 1].0
}