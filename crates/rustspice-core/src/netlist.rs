// SPDX-License-Identifier: Apache-2.0
//! High-speed zero-copy SPICE netlist parser and programmatic [`CircuitBuilder`] API.

use num_complex::Complex64;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};

use crate::diag::{
    audit_element_tail, audit_ic, audit_ignored_dot_card, audit_model_params, audit_nodes,
    audit_number, audit_tran, code, DiagSink, Diagnostic, Elem, KvPair,
};
use crate::error::{SimError, SimResult};
use crate::limits::ResourceLimits;

/// Length of the numeric prefix (`digits . e +-`) that [`parse_spice_number`] reads; the rest is the suffix.
pub(crate) fn number_prefix_len(bytes: &[u8]) -> usize {
    let mut num_end = 0;
    let mut seen_e = false;
    while num_end < bytes.len() {
        let b = bytes[num_end];
        if b.is_ascii_digit() || b == b'.' {
            num_end += 1;
        } else if (b == b'+' || b == b'-') && (num_end == 0 || seen_e) {
            num_end += 1;
            seen_e = false;
        } else if (b == b'e' || b == b'E')
            && !seen_e
            && num_end + 1 < bytes.len()
            && (bytes[num_end + 1].is_ascii_digit()
                || bytes[num_end + 1] == b'+'
                || bytes[num_end + 1] == b'-')
        {
            seen_e = true;
            num_end += 1;
        } else {
            break;
        }
    }
    num_end
}

/// Parses a SPICE numeric literal with engineering unit suffixes (`f`, `p`, `n`, `u`, `m`,
/// `mil`, `k`, `meg`, `g`, `t`).
pub fn parse_spice_number(raw: &str, params: &FxHashMap<String, f64>) -> Option<f64> {
    let trimmed = raw
        .trim()
        .trim_matches(|c| c == '{' || c == '}' || c == '\'' || c == '"');
    if trimmed.is_empty() {
        return None;
    }
    if let Some(&val) = params.get(&trimmed.to_ascii_lowercase()) {
        return Some(val);
    }

    let num_end = number_prefix_len(trimmed.as_bytes());
    if num_end == 0 {
        return None;
    }
    let base: f64 = trimmed[..num_end].parse().ok()?;
    let suffix = trimmed[num_end..].to_ascii_lowercase();
    let mult = if suffix.is_empty() {
        1.0
    } else if suffix.starts_with("meg") || suffix.starts_with('x') {
        1e6
    } else if suffix.starts_with("mil") {
        25.4e-6
    } else {
        match suffix.as_bytes()[0] {
            b't' => 1e12,
            b'g' => 1e9,
            b'k' => 1e3,
            b'm' => 1e-3,
            b'u' => 1e-6,
            b'n' => 1e-9,
            b'p' => 1e-12,
            b'f' => 1e-15,
            b'a' => 1e-18,
            _ => 1.0,
        }
    };
    Some(base * mult)
}

/// Time-dependent waveform specification for independent voltage and current sources.
///
/// Timing fields that the card leaves to their SPICE defaults are `NaN` until [`SourceWaveform::resolve_defaults`]
/// fills them from the `.tran` card (PULSE `tr`/`tf` = tstep, `pw`/`per` = tstop; SIN/SFFM frequencies = 1/tstop;
/// EXP `tau1`/`tau2` = tstep, `td2` = td1 + tstep). `dc_val` is the value used by `.op` / `.dc`: the explicit
/// `DC <v>` (or leading value) of the card, otherwise the waveform's value at `t = 0` (0 for SFFM, as in ngspice).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum SourceWaveform {
    /// Constant DC value.
    Dc(f64),
    /// A Thevenin generator with one or two independently phased tones.
    Rf {
        dc: f64,
        tones: Vec<crate::rf::Tone>,
    },
    /// Periodic trapezoidal pulse: `PULSE(v1 v2 td tr tf pw per)`.
    Pulse {
        dc_val: f64,
        v1: f64,
        v2: f64,
        td: f64,
        tr: f64,
        tf: f64,
        pw: f64,
        per: f64,
    },
    /// Damped sinusoid: `SIN(vo va freq td theta phase)` (phase in degrees).
    Sin {
        dc_val: f64,
        vo: f64,
        va: f64,
        freq: f64,
        td: f64,
        theta: f64,
        #[serde(default)]
        phase: f64,
    },
    /// Rise / fall exponentials: `EXP(v1 v2 td1 tau1 td2 tau2)`.
    Exp {
        dc_val: f64,
        v1: f64,
        v2: f64,
        td1: f64,
        tau1: f64,
        td2: f64,
        tau2: f64,
    },
    /// Piecewise linear `PWL(t1 v1 t2 v2 ...) [r=<t>] [td=<t>]`: `repeat` restarts the sequence at that time
    /// point after the last one, `delay` shifts the whole waveform.
    Pwl {
        dc_val: f64,
        points: Vec<(f64, f64)>,
        repeat: Option<f64>,
        delay: f64,
    },
    /// Single-frequency FM `SFFM(vo va fc mdi fs phasec phases)` (phases in degrees).
    Sffm {
        dc_val: f64,
        vo: f64,
        va: f64,
        fc: f64,
        mdi: f64,
        fs: f64,
        phasec: f64,
        phases: f64,
    },
}

impl SourceWaveform {
    /// Returns the source value during DC operating point analysis.
    #[inline]
    pub fn dc_value(&self) -> f64 {
        match self {
            Self::Dc(v) => *v,
            Self::Rf { dc, .. } => *dc,
            Self::Pulse { dc_val, .. }
            | Self::Sin { dc_val, .. }
            | Self::Exp { dc_val, .. }
            | Self::Pwl { dc_val, .. }
            | Self::Sffm { dc_val, .. } => *dc_val,
        }
    }

    /// Fills the timing fields left to their SPICE defaults (`NaN`) from the `.tran` step and stop time.
    pub fn resolve_defaults(&mut self, tstep: f64, tstop: f64) {
        let fill = |x: &mut f64, v: f64| {
            if x.is_nan() {
                *x = v;
            }
        };
        match self {
            Self::Pulse {
                tr, tf, pw, per, ..
            } => {
                fill(tr, tstep);
                fill(tf, tstep);
                fill(pw, tstop);
                fill(per, tstop);
            }
            Self::Sin { freq, .. } => fill(freq, 1.0 / tstop),
            Self::Exp {
                td1,
                tau1,
                td2,
                tau2,
                ..
            } => {
                fill(tau1, tstep);
                fill(td2, *td1 + tstep);
                fill(tau2, tstep);
            }
            Self::Sffm { fc, fs, .. } => {
                fill(fc, 1.0 / tstop);
                fill(fs, 1.0 / tstop);
            }
            Self::Dc(_) | Self::Rf { .. } | Self::Pwl { .. } => {}
        }
    }

    /// Evaluates the instantaneous source value at simulation time `t` (in seconds).
    /// Note: at `t == 0.0` (initial transient operating point), matches SPICE `v1` / `vo`.
    #[inline]
    pub fn evaluate_at(&self, t: f64) -> f64 {
        const DEG: f64 = std::f64::consts::PI / 180.0;
        match self {
            Self::Dc(v) => *v,
            Self::Rf { dc, tones } => *dc + tones.iter().map(|tone| tone.at(t)).sum::<f64>(),
            &Self::Pulse {
                v1,
                v2,
                td,
                tr,
                tf,
                pw,
                per,
                ..
            } => {
                if t <= td {
                    return v1;
                }
                let mut rel_t = t - td;
                if per > 0.0 {
                    rel_t %= per;
                }
                let tr_eff = tr.max(0.0);
                let tf_eff = tf.max(0.0);
                let pw_eff = pw.max(0.0);
                if rel_t < tr_eff {
                    if tr_eff > 0.0 {
                        v1 + (v2 - v1) * (rel_t / tr_eff)
                    } else {
                        v2
                    }
                } else if rel_t < tr_eff + pw_eff {
                    v2
                } else if rel_t < tr_eff + pw_eff + tf_eff {
                    if tf_eff > 0.0 {
                        v2 + (v1 - v2) * ((rel_t - tr_eff - pw_eff) / tf_eff)
                    } else {
                        v1
                    }
                } else {
                    v1
                }
            }
            &Self::Sin {
                vo,
                va,
                freq,
                td,
                theta,
                phase,
                ..
            } => {
                if t <= td {
                    vo + va * (phase * DEG).sin()
                } else {
                    let dt = t - td;
                    vo + va
                        * (-dt * theta).exp()
                        * (2.0 * std::f64::consts::PI * freq * dt + phase * DEG).sin()
                }
            }
            &Self::Exp {
                v1,
                v2,
                td1,
                tau1,
                td2,
                tau2,
                ..
            } => {
                let mut v = v1;
                if t > td1 {
                    v += (v2 - v1) * (1.0 - (-(t - td1) / tau1).exp());
                }
                if t > td2 {
                    v += (v1 - v2) * (1.0 - (-(t - td2) / tau2).exp());
                }
                v
            }
            Self::Pwl {
                points,
                repeat,
                delay,
                ..
            } => {
                let Some(&(t_first, v_first)) = points.first() else {
                    return 0.0;
                };
                let &(t_last, v_last) = points.last().unwrap_or(&(t_first, v_first));
                let mut tau = t - delay;
                if tau <= t_first {
                    return v_first;
                }
                if tau > t_last {
                    match repeat {
                        Some(r) if *r < t_last => {
                            tau = r + (tau - t_last) % (t_last - r);
                        }
                        _ => return v_last,
                    }
                }
                // first point at or after tau
                let k = points.partition_point(|p| p.0 < tau);
                if k == 0 {
                    return points[0].1;
                }
                let (ta, va) = points[k - 1];
                let (tb, vb) = points[k.min(points.len() - 1)];
                if tb > ta {
                    va + (vb - va) * (tau - ta) / (tb - ta)
                } else {
                    vb
                }
            }
            &Self::Sffm {
                vo,
                va,
                fc,
                mdi,
                fs,
                phasec,
                phases,
                ..
            } => {
                let w = 2.0 * std::f64::consts::PI;
                vo + va
                    * (w * fc * t + phasec * DEG + mdi * (w * fs * t + phases * DEG).sin()).sin()
            }
        }
    }

    /// The first instant strictly after `t` at which the waveform (or its slope) is discontinuous: PULSE corners
    /// `td + k per + {0, tr, tr + pw, tr + pw + tf}`, the start `td` of a delayed SIN, the EXP delays and the PWL
    /// points (with their repetitions). A transient integrator must land on these instants instead of stepping
    /// across them.
    pub fn next_breakpoint(&self, t: f64) -> Option<f64> {
        let earliest = |it: &mut dyn Iterator<Item = f64>| {
            it.filter(|&c| c > t).fold(None, |acc: Option<f64>, c| {
                Some(acc.map_or(c, |a| a.min(c)))
            })
        };
        match self {
            Self::Dc(_) | Self::Rf { .. } | Self::Sffm { .. } => None,
            &Self::Pulse {
                td,
                tr,
                tf,
                pw,
                per,
                ..
            } => {
                let (tr, tf, pw) = (tr.max(0.0), tf.max(0.0), pw.max(0.0));
                let corners = [0.0, tr, tr + pw, tr + pw + tf];
                let first_after = |base: f64, limit: f64| {
                    earliest(&mut corners.iter().filter(|&&c| c < limit).map(|c| base + c))
                };
                if per > 0.0 && per.is_finite() {
                    // `evaluate_at` folds time into one period: the corners of period k, then period k + 1
                    let k = if t > td {
                        ((t - td) / per).floor()
                    } else {
                        0.0
                    };
                    if !k.is_finite() || k > 1e15 {
                        return None;
                    }
                    let base = td + k * per;
                    first_after(base, per).or_else(|| first_after(base + per, per))
                } else {
                    first_after(td, f64::INFINITY)
                }
            }
            &Self::Sin { td, .. } => (td > t).then_some(td),
            &Self::Exp { td1, td2, .. } => earliest(&mut [td1, td2].into_iter()),
            Self::Pwl {
                points,
                repeat,
                delay,
                ..
            } => {
                let tau = t - delay;
                let &(t_last, _) = points.last()?;
                let k = points.partition_point(|p| p.0 <= tau);
                if k < points.len() {
                    return Some(points[k].0 + delay);
                }
                let r = (*repeat).filter(|r| *r < t_last)?;
                let period = t_last - r;
                let cycles = ((tau - t_last) / period).floor().max(0.0);
                if cycles > 1e15 {
                    return None;
                }
                for c in [cycles, cycles + 1.0] {
                    let base = t_last + c * period - r;
                    if let Some(bp) = earliest(
                        &mut points
                            .iter()
                            .filter(|p| p.0 > r)
                            .map(|p| base + p.0 + delay),
                    ) {
                        return Some(bp);
                    }
                }
                None
            }
        }
    }
}

/// SPICE `.model ... D(...)` parameters.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DiodeModelParams {
    /// Perimeter junction (saturation current and capacitance per metre).
    #[serde(default)]
    pub jsw: f64,
    #[serde(default)]
    pub ns: Option<f64>,
    #[serde(default)]
    pub cjp: f64,
    #[serde(default)]
    pub php: Option<f64>,
    #[serde(default)]
    pub mjsw: Option<f64>,
    pub name: String,
    pub is: f64,
    pub n: f64,
    pub rs: f64,
    pub cjo: f64,
    pub vj: f64,
    pub m: f64,
    pub tt: f64,
    /// Band gap for the `IS(T)` law, eV (default 1.11).
    #[serde(default)]
    pub eg: Option<f64>,
    /// Saturation-current temperature exponent (default 3).
    #[serde(default)]
    pub xti: Option<f64>,
    /// Temperature at which the parameters were measured, °C (default: `.options tnom`, else 27).
    #[serde(default)]
    pub tnom: Option<f64>,
    /// Reverse breakdown voltage `BV` (V; `None`: no breakdown).
    #[serde(default)]
    pub bv: Option<f64>,
    /// Current at `-BV`, `IBV` (A, default 1e-3).
    #[serde(default)]
    pub ibv: Option<f64>,
    /// High-injection knee current `IKF` (A; `None`: no knee).
    #[serde(default)]
    pub ikf: Option<f64>,
    /// Recombination saturation current `ISR` (A; `None`: no recombination current).
    #[serde(default)]
    pub isr: Option<f64>,
    /// Recombination emission coefficient `NR` (default 2).
    #[serde(default)]
    pub nr: Option<f64>,
    /// Forward-bias depletion capacitance coefficient `FC` (default 0.5).
    #[serde(default)]
    pub fc: Option<f64>,
}

impl Default for DiodeModelParams {
    fn default() -> Self {
        Self {
            name: "D".to_string(),
            jsw: 0.0,
            ns: None,
            cjp: 0.0,
            php: None,
            mjsw: None,
            is: 1e-14,
            n: 1.0,
            rs: 0.0,
            cjo: 0.0,
            vj: 1.0,
            m: 0.5,
            tt: 0.0,
            eg: None,
            xti: None,
            tnom: None,
            bv: None,
            ibv: None,
            ikf: None,
            isr: None,
            nr: None,
            fc: None,
        }
    }
}

impl DiodeModelParams {
    /// Whether the model needs more than the ideal Shockley equation (series resistance, breakdown, high
    /// injection, recombination current or charge storage).
    pub fn is_extended(&self) -> bool {
        self.rs > 0.0
            || self.jsw > 0.0
            || self.cjp > 0.0
            || self.bv.is_some()
            || self.ikf.is_some()
            || self.isr.is_some()
            || self.cjo > 0.0
            || self.tt > 0.0
    }
}

/// Process parameters from which a level-1 MOSFET model derives the electrical ones its card does not give.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MosProcess {
    /// Oxide thickness `TOX` (m): gives `Cox`, the Meyer gate capacitances and, with `UO`, `KP`.
    pub tox: Option<f64>,
    /// Surface mobility `UO` / `U0` (cm^2/Vs, default 600).
    pub uo: Option<f64>,
    /// Substrate doping `NSUB` (cm^-3): with `TOX`, gives `PHI`, `GAMMA` and `VTO`.
    pub nsub: Option<f64>,
    /// Surface state density `NSS` (cm^-2).
    pub nss: Option<f64>,
    /// Gate type `TPG` (+1 opposite to the substrate, -1 same, 0 aluminium; default 1).
    pub tpg: Option<f64>,
    pub kp_given: bool,
    pub vto_given: bool,
    pub gamma_given: bool,
    pub phi_given: bool,
}

/// Level-1 MOSFET parasitics: lateral diffusion, series resistances and bulk junctions.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MosParasitics {
    /// Lateral diffusion `LD` (m): the effective channel length is `L - 2 LD`.
    pub ld: Option<f64>,
    /// Drain / source series resistances `RD`, `RS` (ohm) and the sheet resistance `RSH` (ohm/sq).
    pub rd: Option<f64>,
    pub rs: Option<f64>,
    pub rsh: Option<f64>,
    /// Bulk junction saturation current `IS` (A, default 1e-14) and its density `JS` (A/m^2).
    pub is: Option<f64>,
    pub js: Option<f64>,
    /// Zero-bias bulk-drain / bulk-source capacitances `CBD`, `CBS` (F).
    pub cbd: Option<f64>,
    pub cbs: Option<f64>,
    /// Bottom (`CJ`, F/m^2) and sidewall (`CJSW`, F/m) junction capacitance densities and their grading.
    pub cj: Option<f64>,
    pub cjsw: Option<f64>,
    pub mj: Option<f64>,
    pub mjsw: Option<f64>,
    /// Junction potential `PB` (V, default 0.8) and forward-bias capacitance coefficient `FC` (default 0.5).
    pub pb: Option<f64>,
    pub fc: Option<f64>,
}

/// Drain / source geometry of one MOSFET instance (areas `AD`/`AS` in m^2, perimeters `PD`/`PS` in m, and the
/// squares `NRD`/`NRS` of `RSH`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MosGeometry {
    pub ad: Option<f64>,
    pub as_: Option<f64>,
    pub pd: Option<f64>,
    pub ps: Option<f64>,
    pub nrd: Option<f64>,
    pub nrs: Option<f64>,
}

/// Polarity of a MOSFET device (`NMOS` or `PMOS`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MosfetType {
    Nmos,
    Pmos,
}

impl MosfetType {
    #[inline]
    pub fn sign(self) -> f64 {
        match self {
            Self::Nmos => 1.0,
            Self::Pmos => -1.0,
        }
    }
}

/// SPICE `.model ... NMOS/PMOS(...)` parameters (supporting Level-1 Shichman-Hodges & EKV).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MosfetModelParams {
    pub name: String,
    pub mos_type: MosfetType,
    pub level: u32,
    pub vto: f64,
    pub kp: f64,
    pub gamma: f64,
    pub phi: f64,
    pub lambda: f64,
    pub cgso: f64,
    pub cgdo: f64,
    pub cgbo: f64,
    pub w_default: f64,
    pub l_default: f64,
    /// Temperature at which the parameters were measured, °C (default: `.options tnom`, else 27).
    #[serde(default)]
    pub tnom: Option<f64>,
    #[serde(default)]
    pub process: MosProcess,
    #[serde(default)]
    pub parasitics: MosParasitics,
    /// Additional parameters for `LEVEL=2, 3, 4 (BSIM1), 6 (MOS6)` models (`None` for Level-1).
    #[serde(default)]
    pub adv: Option<Box<crate::mos_models::MosAdvModelParams>>,
}

impl Default for MosfetModelParams {
    fn default() -> Self {
        Self {
            name: "NMOS".to_string(),
            mos_type: MosfetType::Nmos,
            level: 1,
            vto: 0.0,
            kp: 2e-5,
            gamma: 0.0,
            phi: 0.6,
            lambda: 0.0,
            cgso: 0.0,
            cgdo: 0.0,
            cgbo: 0.0,
            w_default: 100e-6,
            l_default: 100e-6,
            tnom: None,
            process: MosProcess::default(),
            parasitics: MosParasitics::default(),
            adv: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResistorInstance {
    pub name: String,
    pub n_pos: usize,
    pub n_neg: usize,
    pub resistance: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CapacitorInstance {
    pub name: String,
    pub n_pos: usize,
    pub n_neg: usize,
    pub capacitance: f64,
    pub ic: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InductorInstance {
    pub name: String,
    pub n_pos: usize,
    pub n_neg: usize,
    pub inductance: f64,
    pub ic: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VccsInstance {
    pub name: String,
    pub n_pos: usize,
    pub n_neg: usize,
    pub nc_pos: usize,
    pub nc_neg: usize,
    pub gm: f64,
}

/// `.model <name> R(...)`: semiconductor resistor, `R = RSH (L - 2 SHORT) / (W - 2 NARROW)`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResistorModel {
    pub rsh: f64,
    pub narrow: f64,
    pub short: f64,
    /// Width of an instance without `w=` (m).
    pub defw: f64,
}

/// `.model <name> C(...)`: semiconductor capacitor, `C = CJ W' L' + 2 CJSW (W' + L')` with `W' = W - NARROW`,
/// `L' = L - SHORT`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CapacitorModel {
    #[serde(default)]
    pub tc1: f64,
    #[serde(default)]
    pub tc2: f64,
    #[serde(default)]
    pub tnom: Option<f64>,
    pub cj: f64,
    pub cjsw: f64,
    pub narrow: f64,
    pub short: f64,
    /// Width of an instance without `w=` (m).
    pub defw: f64,
}

/// `E` voltage-controlled voltage source: `v(n_pos, n_neg) = sum_k coeffs[k] * v(nc_pos, nc_neg)^k` (`[0, gain]`
/// for the linear card, the `POLY(1)` coefficients otherwise). Its branch current is an MNA unknown.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VcvsInstance {
    pub name: String,
    pub n_pos: usize,
    pub n_neg: usize,
    pub nc_pos: usize,
    pub nc_neg: usize,
    pub coeffs: Vec<f64>,
}

/// `G ... POLY(1)`: the current `sum_k coeffs[k] * v(nc_pos, nc_neg)^k` flows from `n_pos` through the source
/// to `n_neg`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PolyVccsInstance {
    pub name: String,
    pub n_pos: usize,
    pub n_neg: usize,
    pub nc_pos: usize,
    pub nc_neg: usize,
    pub coeffs: Vec<f64>,
}

/// `H` current-controlled voltage source: `v(n_pos, n_neg) = r * i(control)`, `control` naming an independent
/// voltage source. Its branch current is an MNA unknown.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CcvsInstance {
    pub name: String,
    pub n_pos: usize,
    pub n_neg: usize,
    pub control: String,
    pub r: f64,
}

/// `F` current-controlled current source: `gain * i(control)` flows from `n_pos` through the source to `n_neg`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CccsInstance {
    pub name: String,
    pub n_pos: usize,
    pub n_neg: usize,
    pub control: String,
    pub gain: f64,
}

/// `K` coupling of two inductors: mutual inductance `k * sqrt(L1 L2)`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MutualInstance {
    pub name: String,
    pub l1: String,
    pub l2: String,
    pub k: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VoltageSourceInstance {
    pub name: String,
    pub n_pos: usize,
    pub n_neg: usize,
    pub waveform: SourceWaveform,
    /// Small-signal AC magnitude (`AC <mag> [<phase>]`, default `0.0`).
    #[serde(default)]
    pub ac_mag: f64,
    /// Small-signal AC phase in degrees (`AC <mag> [<phase>]`, default `0.0`).
    #[serde(default)]
    pub ac_phase_deg: f64,
    /// Optional 1-based RF S-parameter port number (`portnum <k>` / `P<name>`).
    #[serde(default)]
    pub portnum: Option<usize>,
    /// RF port reference impedance in Ohms (`z0 <val>`, default `50.0`).
    #[serde(default = "default_rf_z0", with = "port_impedance")]
    pub z0: Complex64,
}

fn default_rf_z0() -> Complex64 {
    50.0.into()
}

// Preserve the scalar representation for all existing real-port netlists.
mod port_impedance {
    use super::*;
    pub fn serialize<S: serde::Serializer>(z: &Complex64, s: S) -> Result<S::Ok, S::Error> {
        if z.im == 0.0 {
            s.serialize_f64(z.re)
        } else {
            (z.re, z.im).serialize(s)
        }
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Complex64, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Value {
            Real(f64),
            Pair(f64, f64),
        }
        Ok(match Value::deserialize(d)? {
            Value::Real(r) => r.into(),
            Value::Pair(r, x) => Complex64::new(r, x),
        })
    }
}

/// Linear Touchstone `.sNp` multi-port network element (`Y<name> <nodes...> file="<path.sNp>"`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TouchstoneNPortInstance {
    pub name: String,
    /// Raw node IDs from the card (interpreted as `2*N` differential pairs, `N+1` common-ref, or `N` ground-ref).
    pub nodes: Vec<usize>,
    /// Resolved path to the `.sNp` Touchstone file.
    pub file_path: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CurrentSourceInstance {
    pub name: String,
    pub n_pos: usize,
    pub n_neg: usize,
    pub waveform: SourceWaveform,
    /// Small-signal AC magnitude (`AC <mag> [<phase>]`, default `0.0`).
    #[serde(default)]
    pub ac_mag: f64,
    /// Small-signal AC phase in degrees (`AC <mag> [<phase>]`, default `0.0`).
    #[serde(default)]
    pub ac_phase_deg: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DiodeInstance {
    /// Junction perimeter, metres, including the instance multiplier.
    #[serde(default)]
    pub pj: f64,
    pub name: String,
    pub n_anode: usize,
    pub n_cathode: usize,
    pub model: String,
    pub area: f64,
    /// Instance temperature `temp=`, °C (default: the circuit temperature).
    #[serde(default)]
    pub temp: Option<f64>,
    /// Offset `dtemp=` from the circuit temperature, K.
    #[serde(default)]
    pub dtemp: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MosfetInstance {
    pub name: String,
    pub n_drain: usize,
    pub n_gate: usize,
    pub n_source: usize,
    pub n_bulk: usize,
    pub model: String,
    pub w: Option<f64>,
    pub l: Option<f64>,
    /// Instance multiplier `m=` (parallel copies): the effective width is `m * W`.
    #[serde(default = "unit_multiplier")]
    pub m: f64,
    /// Instance temperature `temp=`, °C (default: the circuit temperature).
    #[serde(default)]
    pub temp: Option<f64>,
    /// Offset `dtemp=` from the circuit temperature, K.
    #[serde(default)]
    pub dtemp: Option<f64>,
    #[serde(default)]
    pub geom: MosGeometry,
}

/// Polarity of a BJT (`NPN` or `PNP`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BjtType {
    Npn,
    Pnp,
}

impl BjtType {
    #[inline]
    pub fn sign(self) -> f64 {
        match self {
            Self::Npn => 1.0,
            Self::Pnp => -1.0,
        }
    }
}

/// SPICE `.model ... NPN/PNP(...)` Gummel-Poon parameters.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BjtModelParams {
    pub name: String,
    pub bjt_type: BjtType,
    pub is: f64,
    pub bf: f64,
    pub br: f64,
    pub nf: f64,
    pub nr: f64,
    pub vaf: Option<f64>,
    pub var: Option<f64>,
    pub ikf: Option<f64>,
    pub ikr: Option<f64>,
    pub ise: f64,
    pub ne: f64,
    pub isc: f64,
    pub nc: f64,
    pub rb: f64,
    pub rc: f64,
    pub re: f64,
    pub cje: f64,
    pub vje: f64,
    pub mje: f64,
    pub cjc: f64,
    pub vjc: f64,
    pub mjc: f64,
    pub fc: f64,
    pub tf: f64,
    pub tr: f64,
    pub eg: Option<f64>,
    pub xti: Option<f64>,
    pub tnom: Option<f64>,
}

impl Default for BjtModelParams {
    fn default() -> Self {
        Self {
            name: "NPN".to_string(),
            bjt_type: BjtType::Npn,
            is: 1e-16,
            bf: 100.0,
            br: 1.0,
            nf: 1.0,
            nr: 1.0,
            vaf: None,
            var: None,
            ikf: None,
            ikr: None,
            ise: 0.0,
            ne: 1.5,
            isc: 0.0,
            nc: 2.0,
            rb: 0.0,
            rc: 0.0,
            re: 0.0,
            cje: 0.0,
            vje: 0.75,
            mje: 0.33,
            cjc: 0.0,
            vjc: 0.75,
            mjc: 0.33,
            fc: 0.5,
            tf: 0.0,
            tr: 0.0,
            eg: None,
            xti: None,
            tnom: None,
        }
    }
}

/// SPICE `.model ... NJF/PJF(...)` JFET parameters.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JfetModelParams {
    pub name: String,
    pub is_p: bool,
    pub vto: f64,
    pub beta: f64,
    pub lambda: f64,
    pub rd: f64,
    pub rs: f64,
    pub is: f64,
    pub cgs: f64,
    pub cgd: f64,
    pub pb: f64,
    pub fc: f64,
    pub tnom: Option<f64>,
}

impl Default for JfetModelParams {
    fn default() -> Self {
        Self {
            name: "NJF".to_string(),
            is_p: false,
            vto: -2.0,
            beta: 1e-4,
            lambda: 0.0,
            rd: 0.0,
            rs: 0.0,
            is: 1e-14,
            cgs: 0.0,
            cgd: 0.0,
            pb: 1.0,
            fc: 0.5,
            tnom: None,
        }
    }
}

/// SPICE `.model ... NMF/PMF(...)` Statz MESFET parameters.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MesfetModelParams {
    pub name: String,
    pub is_p: bool,
    pub vto: f64,
    pub beta: f64,
    pub b: f64,
    pub alpha: f64,
    pub lambda: f64,
    pub rd: f64,
    pub rs: f64,
    pub is: f64,
    pub cgs: f64,
    pub cgd: f64,
    pub pb: f64,
    pub fc: f64,
    pub tnom: Option<f64>,
}

impl Default for MesfetModelParams {
    fn default() -> Self {
        Self {
            name: "NMF".to_string(),
            is_p: false,
            vto: -2.0,
            beta: 2.5e-3,
            b: 0.3,
            alpha: 2.0,
            lambda: 0.0,
            rd: 0.0,
            rs: 0.0,
            is: 1e-14,
            cgs: 0.0,
            cgd: 0.0,
            pb: 1.0,
            fc: 0.5,
            tnom: None,
        }
    }
}

/// SPICE `.model ... SW(...)` or `CSW(...)` switch parameters.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SwitchModelParams {
    pub name: String,
    pub is_current: bool,
    pub threshold: f64,
    pub hysteresis: f64,
    pub ron: f64,
    pub roff: f64,
}

impl Default for SwitchModelParams {
    fn default() -> Self {
        Self {
            name: "SW".to_string(),
            is_current: false,
            threshold: 0.0,
            hysteresis: 0.0,
            ron: 1.0,
            roff: 1e12,
        }
    }
}

/// SPICE `.model ... LTRA(...)` lossy transmission line parameters.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LtraModelParams {
    pub name: String,
    pub r: f64,
    pub l: f64,
    pub c: f64,
    pub g: f64,
    pub len: f64,
}

impl Default for LtraModelParams {
    fn default() -> Self {
        Self {
            name: "LTRA".to_string(),
            r: 0.0,
            l: 0.0,
            c: 0.0,
            g: 0.0,
            len: 1.0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BjtInstance {
    pub name: String,
    pub n_collector: usize,
    pub n_base: usize,
    pub n_emitter: usize,
    pub n_substrate: Option<usize>,
    pub model: String,
    pub area: f64,
    pub temp: Option<f64>,
    pub dtemp: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JfetInstance {
    pub name: String,
    pub n_drain: usize,
    pub n_gate: usize,
    pub n_source: usize,
    pub model: String,
    pub area: f64,
    pub temp: Option<f64>,
    pub dtemp: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MesfetInstance {
    pub name: String,
    pub n_drain: usize,
    pub n_gate: usize,
    pub n_source: usize,
    pub model: String,
    pub area: f64,
    pub temp: Option<f64>,
    pub dtemp: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SwitchInstance {
    pub name: String,
    pub n_pos: usize,
    pub n_neg: usize,
    pub nc_pos: usize,
    pub nc_neg: usize,
    pub model: String,
    pub init_on: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CurrentSwitchInstance {
    pub name: String,
    pub n_pos: usize,
    pub n_neg: usize,
    pub control: String,
    pub model: String,
    pub init_on: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BehaviorInstance {
    pub name: String,
    pub n_pos: usize,
    pub n_neg: usize,
    pub is_voltage: bool,
    pub expr: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TlineInstance {
    pub name: String,
    pub p1_pos: usize,
    pub p1_neg: usize,
    pub p2_pos: usize,
    pub p2_neg: usize,
    pub z0: f64,
    pub td: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LtraInstance {
    pub name: String,
    pub p1_pos: usize,
    pub p1_neg: usize,
    pub p2_pos: usize,
    pub p2_neg: usize,
    pub model: String,
}

fn unit_multiplier() -> f64 {
    1.0
}

/// One `.dc` sweep: an independent source, a resistor (its value in ohm) or `temp` (°C).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DcSweep {
    pub name: String,
    pub start: f64,
    pub stop: f64,
    pub step: f64,
}

/// Frequency sweep spacing for `.ac` and `.noise` analyses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AcSweepType {
    /// Points per decade (`DEC`).
    Dec,
    /// Points per octave (`OCT`).
    Oct,
    /// Linear total number of points (`LIN`).
    Lin,
}

/// Simulation analysis command parsed from `.op`, `.dc`, `.tran`, `.ac`, or `.noise`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum AnalysisCmd {
    /// DC Operating Point (`.op`).
    Op,
    /// DC Sweep (`.dc <source> <start> <stop> <step>`).
    Dc {
        source_name: String,
        start: f64,
        stop: f64,
        step: f64,
        /// Second sweep of a nested `.dc`: the outer loop (the first sweep runs fastest).
        #[serde(default)]
        outer: Option<DcSweep>,
    },
    /// Transient Analysis (`.tran <tstep> <tstop> [<tstart> [<tmax>]] [uic]`).
    Tran {
        tstep: f64,
        tstop: f64,
        tstart: f64,
        tmax: Option<f64>,
        /// `uic`: skip the operating point and start from the element / `.ic` initial conditions.
        #[serde(default)]
        uic: bool,
    },
    /// Small-Signal AC Frequency Sweep (`.ac <dec|oct|lin> <points> <fstart> <fstop>`).
    Ac {
        sweep: AcSweepType,
        points: usize,
        fstart: f64,
        fstop: f64,
    },
    /// Small-Signal Noise Spectral & Integrated Analysis
    /// (`.noise v(<out>[,<ref>]) <input_src> <dec|oct|lin> <points> <fstart> <fstop>`).
    Noise {
        out_pos: usize,
        out_neg: usize,
        input_src: String,
        sweep: AcSweepType,
        points: usize,
        fstart: f64,
        fstop: f64,
    },
    /// Small-Signal Multi-Port S-Parameter & RF Noise Figure Analysis
    /// (`.sp <dec|oct|lin> <points> <fstart> <fstop> [<donoise>]`).
    Sp {
        sweep: AcSweepType,
        points: usize,
        fstart: f64,
        fstop: f64,
        donoise: bool,
    },
}

/// SPICE `.model <name> <osdi_module>(...)` card backed by an OpenVAF OSDI shared library.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct OsdiModelCard {
    pub name: String,
    pub module_name: String,
    pub params: FxHashMap<String, f64>,
}

/// SPICE `N<name> <n1> ... <nk> <model> [k=v ...]` (or `M<name>` mapped to an OSDI model) instance.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct OsdiDeviceInstance {
    pub name: String,
    pub nodes: Vec<usize>,
    pub model: String,
    pub params: FxHashMap<String, f64>,
    pub m: f64,
    pub temp: Option<f64>,
    pub dtemp: Option<f64>,
}

/// Complete parsed SPICE circuit netlist representation.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Netlist {
    pub title: String,
    /// Node name table where index `0` is always Ground (`"0"`).
    /// Non-ground circuit nodes have 1-based node IDs `1..node_names.len()`,
    /// mapping to MNA matrix indices `0..(node_names.len() - 1)`.
    pub node_names: Vec<String>,
    pub node_map: FxHashMap<String, usize>,
    /// Effective multiplicity of devices behind a weighted subcircuit boundary.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub parallel_weights: std::collections::BTreeMap<String, f64>,
    pub params: FxHashMap<String, f64>,
    pub diode_models: FxHashMap<String, DiodeModelParams>,
    pub mosfet_models: FxHashMap<String, MosfetModelParams>,
    #[serde(default)]
    pub resistor_models: FxHashMap<String, ResistorModel>,
    #[serde(default)]
    pub capacitor_models: FxHashMap<String, CapacitorModel>,
    #[serde(default)]
    pub bjt_models: FxHashMap<String, BjtModelParams>,
    #[serde(default)]
    pub jfet_models: FxHashMap<String, JfetModelParams>,
    #[serde(default)]
    pub mesfet_models: FxHashMap<String, MesfetModelParams>,
    #[serde(default)]
    pub switch_models: FxHashMap<String, SwitchModelParams>,
    #[serde(default)]
    pub ltra_models: FxHashMap<String, LtraModelParams>,
    #[serde(default)]
    pub osdi_libraries: Vec<String>,
    /// Permit reuse of transient linearizations for libraries whose model
    /// equations are smooth and do not depend explicitly on time.
    #[serde(default)]
    pub osdi_time_invariant: bool,
    #[serde(default)]
    pub osdi_models: FxHashMap<String, OsdiModelCard>,
    #[serde(default)]
    pub osdi_devices: Vec<OsdiDeviceInstance>,
    pub resistors: Vec<ResistorInstance>,
    pub capacitors: Vec<CapacitorInstance>,
    pub inductors: Vec<InductorInstance>,
    pub vccs: Vec<VccsInstance>,
    pub v_sources: Vec<VoltageSourceInstance>,
    pub i_sources: Vec<CurrentSourceInstance>,
    pub diodes: Vec<DiodeInstance>,
    pub mosfets: Vec<MosfetInstance>,
    #[serde(default)]
    pub bjts: Vec<BjtInstance>,
    #[serde(default)]
    pub jfets: Vec<JfetInstance>,
    #[serde(default)]
    pub mesfets: Vec<MesfetInstance>,
    #[serde(default)]
    pub switches: Vec<SwitchInstance>,
    #[serde(default)]
    pub cswitches: Vec<CurrentSwitchInstance>,
    #[serde(default)]
    pub behaviors: Vec<BehaviorInstance>,
    #[serde(default)]
    pub tlines: Vec<TlineInstance>,
    #[serde(default)]
    pub ltras: Vec<LtraInstance>,
    #[serde(default)]
    pub vcvs: Vec<VcvsInstance>,
    #[serde(default)]
    pub ccvs: Vec<CcvsInstance>,
    #[serde(default)]
    pub cccs: Vec<CccsInstance>,
    #[serde(default)]
    pub poly_vccs: Vec<PolyVccsInstance>,
    #[serde(default)]
    pub mutuals: Vec<MutualInstance>,
    #[serde(default)]
    pub touchstone_nports: Vec<TouchstoneNPortInstance>,
    pub initial_conditions: FxHashMap<usize, f64>,
    /// `.nodeset` initial guesses of the operating point (node -> volts).
    #[serde(default)]
    pub nodesets: FxHashMap<usize, f64>,
    /// `.options gmin=`: conductance across every junction (`None` = 1e-12 S).
    #[serde(default)]
    pub gmin: Option<f64>,
    /// Use second-order Gear integration (`.options method=gear`).
    #[serde(default)]
    pub transient_gear: bool,
    pub analyses: Vec<AnalysisCmd>,
    #[serde(default, skip_serializing_if = "crate::rf::Cards::empty")]
    pub rf: crate::rf::Cards,
    #[serde(skip)]
    pub instance_pins: Vec<crate::rf::InstancePins>,
    /// Source provenance for differentiating hierarchical compact-model cards.
    #[serde(skip)]
    pub hierarchy: Option<std::sync::Arc<Hierarchy>>,
    /// Multipliers folded into primitive area or passive values by the reader.
    #[serde(skip)]
    pub folded_m: std::collections::BTreeMap<String, f64>,
    #[serde(skip)]
    pub capacitor_scale: std::collections::BTreeMap<String, f64>,
    /// Circuit temperature, °C (`.temp`, `.options temp=`; `None` = 27 °C).
    #[serde(default)]
    pub temp: Option<f64>,
    /// Nominal temperature of the model parameters, °C (`.options tnom=`; `None` = 27 °C).
    #[serde(default)]
    pub tnom: Option<f64>,
    /// `tc1/tc2` of the R / C / L elements, kept to re-evaluate their values at another temperature.
    #[serde(default)]
    pub linear_tc: Vec<LinearTc>,
    /// Everything the reader ignored, approximated or re-interpreted (never changes the parsed circuit).
    #[serde(default)]
    pub diagnostics: Vec<Diagnostic>,
}

impl Netlist {
    /// Creates an empty [`Netlist`] with node `0` pre-registered as Ground.
    pub fn new(title: impl Into<String>) -> Self {
        let mut node_map = FxHashMap::default();
        node_map.insert("0".to_string(), 0);
        node_map.insert("gnd".to_string(), 0);
        Self {
            title: title.into(),
            node_names: vec!["0".to_string()],
            node_map,
            ..Default::default()
        }
    }

    /// Interns a node name and returns its 0-based ID (`0` = ground, `1..=N` = active nodes).
    pub fn intern_node(&mut self, raw_name: &str) -> usize {
        let key = raw_name.trim().to_ascii_lowercase();
        if key == "0" || key == "gnd" {
            return 0;
        }
        if let Some(&id) = self.node_map.get(&key) {
            return id;
        }
        let id = self.node_names.len();
        self.node_names.push(raw_name.trim().to_string());
        self.node_map.insert(key, id);
        id
    }

    /// Looks up a node's 1-based ID by name (`0` for ground).
    pub fn find_node(&self, name: &str) -> Option<usize> {
        self.node_map
            .get(&name.trim().to_ascii_lowercase())
            .copied()
    }

    /// Returns the number of non-ground voltage nodes in the circuit.
    #[inline]
    pub fn num_nodes(&self) -> usize {
        self.node_names.len().saturating_sub(1)
    }

    /// Returns the MNA dimension before device-internal nodes: `num_nodes` plus one branch current per
    /// independent voltage source, inductor, `E` and `H` source.
    #[inline]
    pub fn mna_dimension(&self) -> usize {
        self.num_nodes()
            + self.v_sources.len()
            + self.inductors.len()
            + self.vcvs.len()
            + self.ccvs.len()
            + self.behaviors.iter().filter(|b| b.is_voltage).count()
            + 2 * self.tlines.len()
            + 2 * self.ltras.len()
    }

    /// Fails if a source amplitude / frequency or an analysis bound is infinite or NaN.
    ///
    /// A literal such as `1e999` parses to `+inf` (it overflows `f64`). For an independent source amplitude
    /// (`DC`, `PULSE v1 v2`, `SIN vo va freq`) or a `.dc` / `.tran` bound no finite answer exists (the former
    /// behaviour was NaN output rows or an endless run with exit status 0), while ngspice itself fails on
    /// these. Device values (`R`, `C`, `L`, `G`, ...) and the timing fields of `PULSE` / `SIN` are NOT
    /// checked: an infinite resistance is a valid open circuit (both tools agree), and a non-finite
    /// RESULT is caught by the solver (`SimError::NonFiniteSolution`).
    pub fn validate_finite(&self) -> SimResult<()> {
        fn bad(fields: &[(&'static str, f64)]) -> Option<(&'static str, f64)> {
            fields.iter().copied().find(|(_, v)| !v.is_finite())
        }
        // the derived `.op` value last: a non-finite argument is reported by its own name first
        fn waveform_fields(w: &SourceWaveform) -> Vec<(&'static str, f64)> {
            match w {
                SourceWaveform::Rf { dc, tones } => std::iter::once(("bias", *dc))
                    .chain(tones.iter().flat_map(|t| {
                        [
                            ("amplitude", t.peak),
                            ("frequency", t.freq),
                            ("phase", t.phase),
                        ]
                    }))
                    .collect(),
                SourceWaveform::Dc(v) => vec![("dc value", *v)],
                SourceWaveform::Pulse { dc_val, v1, v2, .. } => vec![
                    ("PULSE v1", *v1),
                    ("PULSE v2", *v2),
                    ("PULSE dc value", *dc_val),
                ],
                SourceWaveform::Sin {
                    dc_val,
                    vo,
                    va,
                    freq,
                    ..
                } => {
                    let mut f = vec![("SIN vo", *vo), ("SIN va", *va)];
                    // a NaN frequency is the 1/tstop default, resolved by the transient
                    if !freq.is_nan() {
                        f.push(("SIN frequency", *freq));
                    }
                    f.push(("SIN dc value", *dc_val));
                    f
                }
                SourceWaveform::Exp { dc_val, v1, v2, .. } => {
                    vec![("EXP v1", *v1), ("EXP v2", *v2), ("EXP dc value", *dc_val)]
                }
                SourceWaveform::Pwl { dc_val, points, .. } => {
                    let mut f: Vec<(&'static str, f64)> =
                        points.iter().map(|p| ("PWL value", p.1)).collect();
                    f.extend(points.iter().map(|p| ("PWL time", p.0)));
                    f.push(("PWL dc value", *dc_val));
                    f
                }
                SourceWaveform::Sffm { dc_val, vo, va, .. } => vec![
                    ("SFFM vo", *vo),
                    ("SFFM va", *va),
                    ("SFFM dc value", *dc_val),
                ],
            }
        }
        let fail = |name: &str, field: &str, v: f64| {
            Err(SimError::TopologyError(format!(
                "non-finite value ({v}) for {field} of `{name}`: a numeric literal that overflows f64 (e.g. 1e999) is not a valid source amplitude or analysis bound"
            )))
        };
        for src in &self.v_sources {
            if let Some((f, v)) = bad(&waveform_fields(&src.waveform)) {
                return fail(&src.name, f, v);
            }
        }
        for src in &self.i_sources {
            if let Some((f, v)) = bad(&waveform_fields(&src.waveform)) {
                return fail(&src.name, f, v);
            }
        }
        for a in &self.analyses {
            match a {
                AnalysisCmd::Op => {}
                AnalysisCmd::Dc {
                    start,
                    stop,
                    step,
                    outer,
                    ..
                } => {
                    if let Some((f, v)) =
                        bad(&[("start", *start), ("stop", *stop), ("step", *step)])
                    {
                        return fail(".dc", f, v);
                    }
                    if let Some(o) = outer {
                        if let Some((f, v)) =
                            bad(&[("start2", o.start), ("stop2", o.stop), ("step2", o.step)])
                        {
                            return fail(".dc", f, v);
                        }
                    }
                }
                AnalysisCmd::Tran { tstep, tstop, .. } => {
                    if let Some((f, v)) = bad(&[("tstep", *tstep), ("tstop", *tstop)]) {
                        return fail(".tran", f, v);
                    }
                }
                AnalysisCmd::Ac { fstart, fstop, .. } => {
                    if let Some((f, v)) = bad(&[("fstart", *fstart), ("fstop", *fstop)]) {
                        return fail(".ac", f, v);
                    }
                }
                AnalysisCmd::Noise { fstart, fstop, .. } => {
                    if let Some((f, v)) = bad(&[("fstart", *fstart), ("fstop", *fstop)]) {
                        return fail(".noise", f, v);
                    }
                }
                AnalysisCmd::Sp { fstart, fstop, .. } => {
                    if let Some((f, v)) = bad(&[("fstart", *fstart), ("fstop", *fstop)]) {
                        return fail(".sp", f, v);
                    }
                }
            }
        }
        Ok(())
    }
}

/// Fluent Rust builder for programmatic circuit construction.
pub struct CircuitBuilder {
    netlist: Netlist,
}

impl CircuitBuilder {
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            netlist: Netlist::new(title),
        }
    }

    pub fn add_resistor(mut self, name: &str, n_pos: &str, n_neg: &str, r: f64) -> Self {
        let p = self.netlist.intern_node(n_pos);
        let n = self.netlist.intern_node(n_neg);
        self.netlist.resistors.push(ResistorInstance {
            name: name.to_string(),
            n_pos: p,
            n_neg: n,
            resistance: r,
        });
        self
    }

    pub fn add_capacitor(mut self, name: &str, n_pos: &str, n_neg: &str, c: f64) -> Self {
        let p = self.netlist.intern_node(n_pos);
        let n = self.netlist.intern_node(n_neg);
        self.netlist.capacitors.push(CapacitorInstance {
            name: name.to_string(),
            n_pos: p,
            n_neg: n,
            capacitance: c,
            ic: None,
        });
        self
    }

    pub fn add_inductor(mut self, name: &str, n_pos: &str, n_neg: &str, l: f64) -> Self {
        let p = self.netlist.intern_node(n_pos);
        let n = self.netlist.intern_node(n_neg);
        self.netlist.inductors.push(InductorInstance {
            name: name.to_string(),
            n_pos: p,
            n_neg: n,
            inductance: l,
            ic: None,
        });
        self
    }

    pub fn add_vsource_dc(mut self, name: &str, n_pos: &str, n_neg: &str, v: f64) -> Self {
        let p = self.netlist.intern_node(n_pos);
        let n = self.netlist.intern_node(n_neg);
        self.netlist.v_sources.push(VoltageSourceInstance {
            name: name.to_string(),
            n_pos: p,
            n_neg: n,
            waveform: SourceWaveform::Dc(v),
            ac_mag: 0.0,
            ac_phase_deg: 0.0,
            portnum: None,
            z0: default_rf_z0(),
        });
        self
    }

    pub fn add_isource_dc(mut self, name: &str, n_pos: &str, n_neg: &str, i: f64) -> Self {
        let p = self.netlist.intern_node(n_pos);
        let n = self.netlist.intern_node(n_neg);
        self.netlist.i_sources.push(CurrentSourceInstance {
            name: name.to_string(),
            n_pos: p,
            n_neg: n,
            waveform: SourceWaveform::Dc(i),
            ac_mag: 0.0,
            ac_phase_deg: 0.0,
        });
        self
    }

    pub fn add_diode(mut self, name: &str, anode: &str, cathode: &str, model: &str) -> Self {
        let a = self.netlist.intern_node(anode);
        let c = self.netlist.intern_node(cathode);
        let m_key = model.to_ascii_lowercase();
        self.netlist
            .diode_models
            .entry(m_key.clone())
            .or_insert_with(|| DiodeModelParams {
                name: model.to_string(),
                ..Default::default()
            });
        self.netlist.diodes.push(DiodeInstance {
            pj: 0.0,
            name: name.to_string(),
            n_anode: a,
            n_cathode: c,
            model: m_key,
            area: 1.0,
            temp: None,
            dtemp: None,
        });
        self
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_mosfet(
        mut self,
        name: &str,
        d: &str,
        g: &str,
        s: &str,
        b: &str,
        model: &str,
        w: f64,
        l: f64,
    ) -> Self {
        let nd = self.netlist.intern_node(d);
        let ng = self.netlist.intern_node(g);
        let ns = self.netlist.intern_node(s);
        let nb = self.netlist.intern_node(b);
        let m_key = model.to_ascii_lowercase();
        self.netlist
            .mosfet_models
            .entry(m_key.clone())
            .or_insert_with(|| MosfetModelParams {
                name: model.to_string(),
                mos_type: if m_key.starts_with('p') {
                    MosfetType::Pmos
                } else {
                    MosfetType::Nmos
                },
                vto: if m_key.starts_with('p') { -0.7 } else { 0.7 },
                kp: 120e-6,
                lambda: 0.02,
                ..Default::default()
            });
        self.netlist.mosfets.push(MosfetInstance {
            name: name.to_string(),
            n_drain: nd,
            n_gate: ng,
            n_source: ns,
            n_bulk: nb,
            model: m_key,
            w: Some(w),
            l: Some(l),
            m: 1.0,
            temp: None,
            dtemp: None,
            geom: MosGeometry::default(),
        });
        self
    }

    pub fn build(self) -> Netlist {
        self.netlist
    }
}

#[derive(Clone, Debug)]
struct SubcktDef {
    ports: Vec<String>,
    /// `PARAMS:` defaults of the header, `(name, expression)`.
    params: Vec<(String, String)>,
    lines: Vec<(usize, String)>,
    models: CompactModelCards,
}

/// Index of the first token of `toks` that starts a parameter list: `params:` or a `name=value` / `name = value`
/// assignment.
fn param_list_start(toks: &[&str]) -> usize {
    toks.iter()
        .position(|t| {
            let l = t.to_ascii_lowercase();
            l.starts_with("params:") || t.contains('=')
        })
        .unwrap_or(toks.len())
}

/// The assignments of a `PARAMS:` list (the keyword itself is optional).
fn parse_param_list(text: &str) -> Result<Vec<(String, String)>, String> {
    let lower = text.to_ascii_lowercase();
    let body = match lower.find("params:") {
        Some(i) => format!("{} {}", &text[..i], &text[i + 7..]),
        None => text.to_string(),
    };
    if body.trim().is_empty() {
        return Ok(Vec::new());
    }
    crate::expr::split_assignments(&body)
}

/// `.subckt <name> <ports...> [PARAMS:] [a=1 b={...}]`
fn parse_subckt_header(line: &str) -> Result<(String, SubcktDef), String> {
    let toks: Vec<&str> = line.split_whitespace().collect();
    if toks.len() < 2 {
        return Err(".subckt requires a name".to_string());
    }
    let rest = &toks[2..];
    let k = assignment_start(rest);
    let ports = rest[..k].iter().map(|s| (*s).to_string()).collect();
    let params = parse_param_list(&rest[k..].join(" "))?;
    Ok((
        toks[1].to_ascii_lowercase(),
        SubcktDef {
            ports,
            params,
            lines: Vec::new(),
            models: CompactModelCards::default(),
        },
    ))
}

/// `.func <name>(<args>) [=] <body>`
fn parse_func_card(rest: &str) -> Result<(String, crate::expr::FuncDef), String> {
    let rest = rest.trim();
    let open = rest.find('(').ok_or("`.func` needs `name(args)`")?;
    let close = rest[open..]
        .find(')')
        .ok_or("`.func` argument list is not closed")?
        + open;
    let name = rest[..open].trim().to_ascii_lowercase();
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err(format!("`{name}` is not a function name"));
    }
    let params: Vec<String> = rest[open + 1..close]
        .split(',')
        .map(|a| a.trim().to_ascii_lowercase())
        .filter(|a| !a.is_empty())
        .collect();
    let body = rest[close + 1..].trim().trim_start_matches('=').trim();
    if body.is_empty() {
        return Err(format!("`.func {name}` has no body"));
    }
    Ok((
        name,
        crate::expr::FuncDef {
            params,
            body: crate::expr::unwrap_delimiters(body).to_string(),
        },
    ))
}

/// Mutable state shared by the second parsing pass.
#[derive(Default)]
struct ParseState {
    /// Hashes of the lower-cased element names seen so far (duplicate detection without allocation).
    seen_names: FxHashSet<u64>,
    /// Element `ic=` fields (line, description) whose severity depends on `uic`.
    pending_elem_ic: Vec<(usize, String)>,
    /// Line of the first `.tran ... uic` card.
    uic_line: Option<usize>,
    /// R / C / L temperature coefficients, applied once the circuit temperature is known (a `.temp` card may
    /// follow the element).
    pending_tc: Vec<PendingTc>,
    /// Element references checked once every card is read: (line, element, referenced name, `V` or `L`).
    controls: Vec<(usize, String, String, u8)>,
    mos_geometry: MosGeometryOptions,
    /// Directory of the input deck (used to resolve relative Touchstone `.sNp` file paths).
    deck_dir: Option<std::path::PathBuf>,
}

#[derive(Clone, Copy)]
struct MosGeometryOptions {
    scale: f64,
    width_per_finger: bool,
}

impl Default for MosGeometryOptions {
    fn default() -> Self {
        Self {
            scale: 1.0,
            width_per_finger: false,
        }
    }
}

fn read_model_options(
    lines: &[(usize, String)],
    scope: crate::expr::Scope<'_>,
) -> SimResult<(MosGeometryOptions, Option<f64>)> {
    let mut geometry = MosGeometryOptions::default();
    let mut tnom = None;
    for (line_no, line) in lines {
        let command = line.split_whitespace().next().unwrap_or_default();
        if !matches!(
            command.to_ascii_lowercase().as_str(),
            ".options" | ".option" | ".opt"
        ) {
            continue;
        }
        let evaluated =
            crate::expr::substitute(&line[command.len()..], scope).map_err(|message| {
                SimError::ParseError {
                    line: *line_no,
                    message,
                }
            })?;
        for param in scan_key_values(&evaluated, scope.globals) {
            match (param.key.as_str(), param.val) {
                ("scale", Some(scale)) if scale.is_finite() && scale > 0.0 => {
                    geometry.scale = scale;
                }
                ("wnflag", Some(0.0)) => geometry.width_per_finger = false,
                ("wnflag", Some(1.0)) => geometry.width_per_finger = true,
                ("tnom", Some(value)) => {
                    tnom = Some(check_temperature(value, "`.options tnom`", *line_no)?);
                }
                ("scale" | "wnflag", _) => {
                    return Err(SimError::ParseError {
                        line: *line_no,
                        message: format!(
                            "invalid MOS geometry option `{}={}`",
                            param.key, param.raw
                        ),
                    });
                }
                _ => {}
            }
        }
    }
    Ok((geometry, tnom))
}

impl MosGeometryOptions {
    fn scale_instance(self, params: &mut FxHashMap<String, f64>) {
        for key in ["l", "w", "ps", "pd", "sa", "sb", "sd"] {
            if let Some(value) = params.get_mut(key) {
                *value *= self.scale;
            }
        }
        for key in ["as", "ad"] {
            if let Some(value) = params.get_mut(key) {
                *value *= self.scale * self.scale;
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum LinearKind {
    R,
    C,
    L,
}

/// Polynomial temperature coefficients of one R / C / L: `value(T) = nominal (1 + tc1 dT + tc2 dT^2)`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LinearTc {
    /// Model nominal temperature, overriding the circuit default.
    #[serde(default)]
    pub tnom: Option<f64>,
    pub kind: LinearKind,
    pub index: usize,
    /// Value at the nominal temperature.
    pub nominal: f64,
    pub tc1: f64,
    pub tc2: f64,
    /// Instance `temp=` (°C), overriding the circuit temperature.
    pub temp: Option<f64>,
    pub dtemp: f64,
}

struct PendingTc {
    tnom: Option<f64>,
    kind: LinearKind,
    index: usize,
    tc1: f64,
    tc2: f64,
    temp: Option<f64>,
    dtemp: f64,
    line: usize,
}

impl Netlist {
    fn linear_value_mut(&mut self, kind: LinearKind, index: usize) -> (&str, &mut f64) {
        match kind {
            LinearKind::R => {
                let r = &mut self.resistors[index];
                (&r.name, &mut r.resistance)
            }
            LinearKind::C => {
                let c = &mut self.capacitors[index];
                (&c.name, &mut c.capacitance)
            }
            LinearKind::L => {
                let l = &mut self.inductors[index];
                (&l.name, &mut l.inductance)
            }
        }
    }

    /// Sets the circuit temperature (°C) and re-evaluates the R / C / L values that carry `tc1/tc2`. The device
    /// models read the temperature when the netlist is compiled.
    pub fn set_temperature(&mut self, t: f64) -> SimResult<()> {
        check_temperature(t, "temperature", 0)?;
        self.temp = Some(t);
        let tnom = self.tnom.unwrap_or(crate::temperature::DEFAULT_TEMP_C);
        for k in 0..self.linear_tc.len() {
            let tc = self.linear_tc[k].clone();
            let dt = tc.temp.unwrap_or(t) + tc.dtemp - tc.tnom.unwrap_or(tnom);
            let f = crate::temperature::tc_factor(tc.tc1, tc.tc2, dt);
            let (name, value) = self.linear_value_mut(tc.kind, tc.index);
            if f <= 0.0 {
                return Err(SimError::TopologyError(format!(
                    "{name}: the temperature factor 1 + tc1 dT + tc2 dT^2 = {f} at {t} °C is not positive"
                )));
            }
            *value = tc.nominal * f;
        }
        Ok(())
    }
}

impl PendingTc {
    /// Records the `tc1/tc2/temp/dtemp` fields of the element just pushed (nothing when it has none).
    fn record(
        state: &mut ParseState,
        kind: LinearKind,
        index: usize,
        kv: &FxHashMap<String, f64>,
        model: Option<&CapacitorModel>,
        line: usize,
    ) {
        let get = |k: &str| kv.get(k).copied();
        let tc1 = get("tc1")
            .or_else(|| model.map(|m| m.tc1))
            .unwrap_or_default();
        let tc2 = get("tc2")
            .or_else(|| model.map(|m| m.tc2))
            .unwrap_or_default();
        if tc1 == 0.0 && tc2 == 0.0 {
            return;
        }
        state.pending_tc.push(PendingTc {
            tnom: model.and_then(|m| m.tnom),
            kind,
            index,
            tc1,
            tc2,
            temp: get("temp"),
            dtemp: get("dtemp").unwrap_or(0.0),
            line,
        });
    }
}

/// Lowest temperature a deck may ask for, °C.
const ABSOLUTE_ZERO_C: f64 = -crate::temperature::KELVIN;

fn check_temperature(t: f64, what: &str, line: usize) -> SimResult<f64> {
    if t.is_finite() && t > ABSOLUTE_ZERO_C {
        Ok(t)
    } else {
        Err(SimError::ParseError {
            line,
            message: format!(
                "{what} = {t} °C is at or below absolute zero ({ABSOLUTE_ZERO_C} °C): no physical operating point exists"
            ),
        })
    }
}

fn name_hash(name: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in name.bytes() {
        h ^= u64::from(b.to_ascii_lowercase());
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Shortens a source line for use inside a diagnostic.
fn clip(text: &str) -> String {
    const MAX: usize = 60;
    if text.len() <= MAX {
        return text.to_string();
    }
    let mut end = MAX;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

/// Parses a complete SPICE netlist string into a [`Netlist`] AST with default [`ResourceLimits`].
///
/// Constructs the reader ignores, approximates or re-interprets are recorded in [`Netlist::diagnostics`]
/// (they never change the parsed circuit and never fail the parse).
pub fn parse_netlist(src: &str) -> SimResult<Netlist> {
    parse_netlist_with_limits(src, &ResourceLimits::default())
}

/// Like [`parse_netlist`] with explicit hierarchy-expansion budgets (`max_subckt_depth`,
/// `max_expanded_cards`, `max_expanded_bytes`).
pub fn parse_netlist_with_limits(src: &str, limits: &ResourceLimits) -> SimResult<Netlist> {
    parse_source(src, None, limits, &[])
}

/// Like [`parse_netlist_with_limits`] with pre-registered OpenVAF `.osdi` shared library paths.
pub fn parse_netlist_with_osdi(
    src: &str,
    limits: &ResourceLimits,
    extra_osdi: &[std::path::PathBuf],
) -> SimResult<Netlist> {
    parse_source(src, None, limits, extra_osdi)
}

/// Reads and parses the deck file at `path`; `.include` / `.lib` names resolve against its directory.
pub fn parse_netlist_file(path: &std::path::Path, limits: &ResourceLimits) -> SimResult<Netlist> {
    parse_netlist_file_with_osdi(path, limits, &[])
}

/// Reads and parses the deck file at `path` with additional OpenVAF `.osdi` libraries pre-loaded.
pub fn parse_netlist_file_with_osdi(
    path: &std::path::Path,
    limits: &ResourceLimits,
    extra_osdi: &[std::path::PathBuf],
) -> SimResult<Netlist> {
    let bytes = std::fs::read(path).map_err(|e| SimError::ParseError {
        line: 0,
        message: format!("cannot read `{}`: {e}", path.display()),
    })?;
    let src = crate::include::decode_deck(&bytes)?;
    parse_source(&src, Some(path), limits, extra_osdi)
}

/// Parses in-memory SPICE text `src` while resolving `.include` / `.lib` / relative `.osdi`
/// paths against `deck_path`'s directory.
pub fn parse_netlist_source_at(
    src: &str,
    deck_path: &std::path::Path,
    limits: &ResourceLimits,
    extra_osdi: &[std::path::PathBuf],
) -> SimResult<Netlist> {
    parse_source(src, Some(deck_path), limits, extra_osdi)
}

fn parse_source(
    src: &str,
    deck: Option<&std::path::Path>,
    limits: &ResourceLimits,
    extra_osdi: &[std::path::PathBuf],
) -> SimResult<Netlist> {
    parse_point(src, deck, limits, extra_osdi, &Default::default())
}

/// Apply step values before resolving dependent parameters, conditions and instance scopes.
pub fn parse_point(
    src: &str,
    deck: Option<&std::path::Path>,
    limits: &ResourceLimits,
    extra_osdi: &[std::path::PathBuf],
    overrides: &std::collections::BTreeMap<String, f64>,
) -> SimResult<Netlist> {
    let source = std::sync::Arc::new(Hierarchy {
        physical: crate::include::expand(src, deck, limits)?.into(),
        deck: deck.map(ToOwned::to_owned),
        limits: *limits,
        extra_osdi: extra_osdi.to_vec(),
        overrides: overrides.clone(),
        weighted: Default::default(),
    });
    source.expand(None)
}

/// Re-specialize model and passive expressions with a single local override.
/// Keep the original include snapshot and expansion budgets. No global
/// parameter mutation or text replacement is involved.
#[derive(Clone, Debug, PartialEq)]
pub struct Hierarchy {
    physical: std::sync::Arc<[crate::include::SourceLine]>,
    deck: Option<std::path::PathBuf>,
    limits: ResourceLimits,
    extra_osdi: Vec<std::path::PathBuf>,
    overrides: std::collections::BTreeMap<String, f64>,
    weighted: std::collections::BTreeSet<String>,
}

impl Hierarchy {
    /// Use a continuous terminal-current multiplier even at integral m.
    pub fn weighted(&self, names: std::collections::BTreeSet<String>) -> SimResult<Netlist> {
        let mut source = self.clone();
        source.weighted.extend(names);
        std::sync::Arc::new(source).expand(None)
    }
    pub fn with_parameter(
        self: &std::sync::Arc<Self>,
        name: &str,
        key: &str,
        value: f64,
    ) -> SimResult<Netlist> {
        self.expand(Some((name, key, value)))
    }
    fn expand(
        self: &std::sync::Arc<Self>,
        change: Option<(&str, &str, f64)>,
    ) -> SimResult<Netlist> {
        parse_hierarchy(self, change)
    }
}

fn parse_hierarchy(
    source: &std::sync::Arc<Hierarchy>,
    change: Option<(&str, &str, f64)>,
) -> SimResult<Netlist> {
    let physical = &source.physical;
    let limits = &source.limits;
    let deck = source.deck.as_deref();
    let extra_osdi = &source.extra_osdi;
    let overrides = &source.overrides;
    let mut sink = DiagSink::new();
    let mut logical_lines: Vec<(usize, String)> = Vec::new();
    let mut title = String::from("Untitled SPICE Deck");
    let mut in_control_block = false;
    let mut control_start = 0usize;
    let mut control_lines = 0usize;
    let mut control_osdi_paths: Vec<String> = Vec::new();
    let mut control_only_pre_osdi = true;
    let deck_dir = deck.and_then(|p| p.parent());
    let resolve_osdi = |raw: &str| -> String {
        let cleaned = raw.trim().trim_matches('"').trim_matches('\'');
        let p = std::path::Path::new(cleaned);
        if p.is_absolute() {
            cleaned.to_string()
        } else if let Some(dir) = deck_dir {
            dir.join(p).to_string_lossy().into_owned()
        } else {
            cleaned.to_string()
        }
    };

    for (idx, phys) in physical.iter().enumerate() {
        let line_no = phys.line;
        let trimmed = phys.text.trim();
        // SPICE: physical line 1 is the title, whatever it holds (blank, a comment, something card-like)
        if idx == 0 {
            if !trimmed.is_empty() {
                title = trimmed.to_string();
            }
            if trimmed.starts_with('.') {
                sink.note(
                    line_no,
                    code::TITLE_LINE,
                    format!(
                        "line 1 `{}` is the title (SPICE convention) and is not simulated",
                        clip(trimmed)
                    ),
                );
            }
            continue;
        }
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('*') || trimmed.starts_with(';') {
            continue;
        }
        let lower_head = trimmed.to_ascii_lowercase();
        if lower_head.starts_with(".control") {
            in_control_block = true;
            control_start = line_no;
            control_lines = 0;
            control_only_pre_osdi = true;
            continue;
        }
        if in_control_block && !lower_head.starts_with(".endc") {
            // `pre_osdi <path>` loads OpenVAF shared libraries; output/run commands are harmless to skip;
            // anything else that alters the circuit or analyses is refused.
            let mut ws = trimmed.split_whitespace();
            let cmd = ws.next().unwrap_or("").to_ascii_lowercase();
            if cmd == "pre_osdi" {
                for tok in ws {
                    let resolved = resolve_osdi(tok);
                    if !resolved.is_empty() {
                        control_osdi_paths.push(resolved);
                    }
                }
            } else {
                control_only_pre_osdi = false;
                const HARMLESS: &[&str] = &[
                    "run", "write", "wrdata", "print", "plot", "echo", "quit", "exit", "display",
                    "setplot", "rusage", "listing", "show", "showmod", "version", "destroy", "*",
                ];
                if !cmd.starts_with('*') && !HARMLESS.contains(&cmd.as_str()) {
                    sink.fatal(
                        line_no,
                        format!("`.control` command `{cmd}` is not supported (control scripts are not executed)"),
                    );
                }
            }
        }
        if lower_head.starts_with(".endc") {
            if in_control_block {
                if !(control_only_pre_osdi && !control_osdi_paths.is_empty()) {
                    sink.warn(
                        control_start,
                        code::IGNORED_ANALYSIS,
                        format!(
                            ".control block ({control_lines} lines) is ignored: scripted commands (alter, run, let, ...) are not executed"
                        ),
                    );
                }
            } else {
                sink.warn(
                    line_no,
                    code::MALFORMED_INPUT,
                    "`.endc` without a matching `.control` was ignored",
                );
            }
            in_control_block = false;
            continue;
        }
        if in_control_block {
            control_lines += 1;
            continue;
        }
        // Strip inline comments: `;` anywhere, `$` at the start of a token (after a blank or a comma), so node
        // names such as `n$1` survive
        let no_semicolon = trimmed.split(';').next().unwrap_or("");
        let dollar = no_semicolon
            .char_indices()
            .find(|&(i, c)| {
                c == '$'
                    && (i == 0
                        || no_semicolon[..i]
                            .chars()
                            .next_back()
                            .is_some_and(|p| p.is_whitespace() || p == ','))
            })
            .map_or(no_semicolon.len(), |(i, _)| i);
        let clean = no_semicolon[..dollar].trim();
        if clean.is_empty() {
            continue;
        }
        if clean.contains('\u{FFFD}') {
            return Err(SimError::ParseError {
                line: line_no,
                message: "the card contains bytes that are not valid UTF-8 (only the title and comments may)"
                    .to_string(),
            });
        }
        if let Some(cont) = clean.strip_prefix('+') {
            if let Some(last) = logical_lines.last_mut() {
                last.1.push(' ');
                last.1.push_str(cont.trim());
            } else {
                sink.warn(
                    line_no,
                    code::MALFORMED_INPUT,
                    "continuation line `+...` has no preceding card and was ignored",
                );
            }
        } else {
            logical_lines.push((line_no, clean.to_string()));
        }
    }
    if in_control_block {
        sink.warn(
            control_start,
            code::IGNORED_ANALYSIS,
            format!(
                ".control block ({control_lines} lines, never closed by .endc) is ignored: scripted commands are not executed"
            ),
        );
    }

    let mut netlist = Netlist::new(title);
    let mut subckts: FxHashMap<String, SubcktDef> = FxHashMap::default();
    // open `.subckt` definitions (a definition inside another one is hoisted to the circuit-wide namespace)
    let mut open_subckts: Vec<(usize, String, SubcktDef)> = Vec::new();
    let mut top_lines: Vec<(usize, String)> = Vec::new();
    let mut param_defs: Vec<(String, String)> = Vec::new();
    let mut param_lines: FxHashMap<String, usize> = FxHashMap::default();
    let mut funcs: FxHashMap<String, crate::expr::FuncDef> = FxHashMap::default();
    let mut model_lines: Vec<(usize, String)> = Vec::new();
    let mut compact_models = CompactModelCards::default();
    let mut global_nodes: FxHashSet<String> = FxHashSet::default();

    // Pre-pass 1a: collect top-level `.param` and `.func` definitions (outside `.subckt` bodies)
    // so `.if` / `.elseif` / `.else` / `.endif` blocks can be evaluated before `.model`/`.subckt`/element parsing.
    let mut subckt_depth = 0usize;
    let mut non_param_lines: Vec<(usize, String)> = Vec::with_capacity(logical_lines.len());
    for (line_no, line) in logical_lines {
        let lower = line.to_ascii_lowercase();
        let is_card = |kw: &str| {
            lower.starts_with(kw)
                && lower[kw.len()..]
                    .chars()
                    .next()
                    .is_none_or(|c| c.is_whitespace())
        };
        if is_card(".subckt") {
            subckt_depth += 1;
            non_param_lines.push((line_no, line));
            continue;
        }
        if is_card(".ends") {
            subckt_depth = subckt_depth.saturating_sub(1);
            non_param_lines.push((line_no, line));
            continue;
        }
        if subckt_depth == 0 {
            if is_card(".param") || is_card(".params") {
                match crate::expr::split_assignments(
                    &line[line.split_whitespace().next().unwrap().len()..],
                ) {
                    Ok(defs) => {
                        for (k, v) in defs {
                            param_lines.insert(k.clone(), line_no);
                            param_defs.push((k, v));
                        }
                    }
                    Err(e) => sink.fatal(line_no, format!("`.param`: {e}")),
                }
                continue;
            }
            if is_card(".func") {
                match parse_func_card(&line[5..]) {
                    Ok((name, def)) => {
                        funcs.insert(name, def);
                    }
                    Err(e) => sink.fatal(line_no, format!("`.func`: {e}")),
                }
                continue;
            }
        }
        non_param_lines.push((line_no, line));
    }
    let mut point = overrides.clone();
    for (line_no, line) in &non_param_lines {
        if line
            .split_whitespace()
            .next()
            .is_some_and(|s| s.eq_ignore_ascii_case(".step"))
        {
            let axis = crate::rf::Step::parse(line).map_err(|message| SimError::ParseError {
                line: *line_no,
                message,
            })?;
            if axis.name != "temp" {
                point.entry(axis.name).or_insert(axis.values[0]);
            }
        }
    }
    param_defs.retain(|(k, _)| !point.contains_key(k));
    param_defs.extend(
        point
            .iter()
            .map(|(key, value)| (key.clone(), format!("{value:e}"))),
    );
    for (name, reason) in crate::expr::resolve_params(&param_defs, &mut netlist.params, &funcs) {
        sink.fatal(
            param_lines.get(&name).copied().unwrap_or(0),
            format!("`.param {name}` cannot be evaluated: {reason}"),
        );
    }

    // Pre-pass 1b: evaluate top-level `.if` / `.elseif` / `.else` / `.endif` conditional blocks
    // (leaving `.subckt` bodies intact so parametric `.if` inside subcircuits uses instance scope).
    let top_scope = crate::expr::Scope {
        globals: &netlist.params,
        locals: None,
        funcs: &funcs,
    };
    let filtered_lines = filter_conditionals(&non_param_lines, top_scope, true)?;

    // First pass: collect `.model`, `.global`, and `.subckt` definitions from the active branches
    for (line_no, line) in filtered_lines {
        let lower = line.to_ascii_lowercase();
        let is_card = |kw: &str| {
            lower.starts_with(kw)
                && lower[kw.len()..]
                    .chars()
                    .next()
                    .is_none_or(|c| c.is_whitespace())
        };
        if is_card(".subckt") {
            let (name, def) =
                parse_subckt_header(&line).map_err(|message| SimError::ParseError {
                    line: line_no,
                    message,
                })?;
            open_subckts.push((line_no, name, def));
            continue;
        }
        if is_card(".ends") {
            if let Some((_, name, def)) = open_subckts.pop() {
                subckts.insert(name, def);
            } else {
                sink.warn(
                    line_no,
                    code::MALFORMED_INPUT,
                    "`.ends` without a matching `.subckt` was ignored",
                );
            }
            continue;
        }
        if is_card(".model") {
            if let Some((_, _, sub)) = open_subckts.last_mut() {
                if needs_instance_model_scope(&line) {
                    sub.models.insert(line_no, line);
                } else {
                    // Preserve circuit-wide visibility of legacy, parameter-independent cards.
                    model_lines.push((line_no, line));
                }
            } else if bsim_level(&line).is_some() {
                compact_models.insert(line_no, line);
            } else {
                model_lines.push((line_no, line));
            }
            continue;
        }
        if let Some((_, _, sub)) = open_subckts.last_mut() {
            sub.lines.push((line_no, line));
            continue;
        }
        if is_card(".global") {
            for n in line.split_whitespace().skip(1) {
                global_nodes.insert(n.to_ascii_lowercase());
            }
            continue;
        }
        if is_card(".osdi") || is_card(".pre_osdi") {
            for tok in line.split_whitespace().skip(1) {
                let resolved = resolve_osdi(tok);
                if !resolved.is_empty() {
                    netlist.osdi_libraries.push(resolved);
                }
            }
            continue;
        }
        top_lines.push((line_no, line));
    }
    for p in control_osdi_paths {
        netlist.osdi_libraries.push(p);
    }
    for p in extra_osdi {
        netlist
            .osdi_libraries
            .push(p.to_string_lossy().into_owned());
    }
    // Deduplicate OSDI library paths and inspect exported module names before parsing `.model` cards.
    let mut osdi_modules: rustc_hash::FxHashSet<String> = rustc_hash::FxHashSet::default();
    if !netlist.osdi_libraries.is_empty() {
        let mut seen = rustc_hash::FxHashSet::default();
        netlist.osdi_libraries.retain(|p| seen.insert(p.clone()));
        for path in &netlist.osdi_libraries {
            let lib = crate::osdi::OsdiLoadedLibrary::load(path)?;
            for desc in lib.descriptors() {
                osdi_modules.insert(desc.name.to_ascii_lowercase());
            }
        }
    }
    if let Some((start, name, _)) = open_subckts.first() {
        return Err(SimError::ParseError {
            line: *start,
            message: format!("`.subckt {name}` has no matching `.ends`"),
        });
    }
    let (mos_geometry, tnom) = read_model_options(&top_lines, top_scope)?;
    netlist.tnom = tnom;
    for (line_no, line) in model_lines {
        let scope = crate::expr::Scope {
            globals: &netlist.params,
            locals: None,
            funcs: &funcs,
        };
        let text = crate::expr::substitute(&line, scope).map_err(|e| SimError::ParseError {
            line: line_no,
            message: format!("{e} in `{}`", clip(&line)),
        })?;
        parse_model_card(line_no, &text, &mut netlist, &osdi_modules, &mut sink)?;
    }

    // Expand subcircuits (`X...`) with an explicit stack: bounded by `limits`, never by the call stack
    let scope = crate::expr::Scope {
        globals: &netlist.params,
        locals: None,
        funcs: &funcs,
    };
    let expanded = expand_subcircuits(
        &top_lines,
        &subckts,
        &compact_models,
        scope,
        &global_nodes,
        limits,
        mos_geometry,
        &source.weighted,
        change,
    )?;
    if !expanded.instance_pins.is_empty() {
        netlist.hierarchy = Some(source.clone());
    }
    netlist.parallel_weights = expanded.parallel_weights;
    netlist.instance_pins = expanded.instance_pins;
    for (line_no, line) in expanded.models {
        parse_model_card(line_no, &line, &mut netlist, &osdi_modules, &mut sink)?;
    }

    // Second pass: parse all elements and analysis cards
    let mut state = ParseState {
        mos_geometry,
        deck_dir: deck_dir.map(std::path::Path::to_path_buf),
        ..ParseState::default()
    };
    state.seen_names.reserve(expanded.lines.len());
    for (line_no, line) in expanded.lines {
        parse_statement(line_no, &line, &mut netlist, &mut sink, &mut state)?;
    }

    for (line, element, target, kind) in std::mem::take(&mut state.controls) {
        let found = if kind == b'V' {
            netlist
                .v_sources
                .iter()
                .any(|v| v.name.eq_ignore_ascii_case(&target))
        } else {
            netlist
                .inductors
                .iter()
                .any(|l| l.name.eq_ignore_ascii_case(&target))
        };
        if !found {
            let what = if kind == b'V' {
                "independent voltage source"
            } else {
                "inductor"
            };
            sink.fatal(
                line,
                format!("{element}: `{target}` is not an {what} of the circuit"),
            );
        }
    }

    let circuit_temp = netlist.temp.unwrap_or(crate::temperature::DEFAULT_TEMP_C);
    let tnom = netlist.tnom.unwrap_or(crate::temperature::DEFAULT_TEMP_C);
    for p in std::mem::take(&mut state.pending_tc) {
        let t = check_temperature(
            p.temp.unwrap_or(circuit_temp) + p.dtemp,
            "device temperature",
            p.line,
        )?;
        let f = crate::temperature::tc_factor(p.tc1, p.tc2, t - p.tnom.unwrap_or(tnom));
        let (_, nominal) = netlist.linear_value_mut(p.kind, p.index);
        let nominal = *nominal;
        netlist.linear_tc.push(LinearTc {
            tnom: p.tnom,
            kind: p.kind,
            index: p.index,
            nominal,
            tc1: p.tc1,
            tc2: p.tc2,
            temp: p.temp,
            dtemp: p.dtemp,
        });
        let (name, value) = netlist.linear_value_mut(p.kind, p.index);
        if f <= 0.0 {
            sink.warn(
                p.line,
                code::MALFORMED_INPUT,
                format!("{name}: the temperature factor 1 + tc1 dT + tc2 dT^2 = {f} at {t} °C is not positive; the value is used as written"),
            );
        } else {
            *value *= f;
        }
    }
    if state.uic_line.is_none() {
        for (ln, what) in std::mem::take(&mut state.pending_elem_ic) {
            sink.note(
                ln,
                code::IGNORED_IC,
                format!("{what} is not applied: element initial conditions only take effect with `.tran ... uic` (as in SPICE)"),
            );
        }
    }

    if netlist.analyses.is_empty() && netlist.rf.hb.is_none() && netlist.rf.pss.is_none() {
        netlist.analyses.push(AnalysisCmd::Op);
        if sink.has(code::IGNORED_ANALYSIS) {
            sink.warn(
                0,
                code::IGNORED_ANALYSIS,
                "no supported analysis card (.op/.dc/.tran) remains: a DC .op is run instead",
            );
        } else {
            sink.note(
                0,
                code::IGNORED_ANALYSIS,
                "no .op/.dc/.tran card found: a DC .op is run",
            );
        }
    }

    if let Some((line, message)) = sink.take_fatal() {
        return Err(SimError::ParseError { line, message });
    }
    netlist.diagnostics = sink.finish();
    netlist.validate_finite()?;

    Ok(netlist)
}

/// Evaluates `.if` / `.elseif` / `.else` / `.endif` conditional blocks against `scope`.
/// When `skip_subckt_bodies` is `true`, lines inside `.subckt ... .ends` are passed through
/// untouched (if the enclosing top-level branch is active) so parametric `.if` blocks inside
/// subcircuits are evaluated per instance during subcircuit expansion.
fn filter_conditionals(
    lines: &[(usize, String)],
    scope: crate::expr::Scope<'_>,
    skip_subckt_bodies: bool,
) -> SimResult<Vec<(usize, String)>> {
    struct IfFrame {
        line: usize,
        parent_active: bool,
        any_taken: bool,
        current_active: bool,
        seen_else: bool,
    }
    let mut stack: Vec<IfFrame> = Vec::new();
    let mut out: Vec<(usize, String)> = Vec::with_capacity(lines.len());
    let mut subckt_depth = 0usize;

    for (line_no, line) in lines {
        let lower = line.to_ascii_lowercase();
        let is_card = |kw: &str| {
            lower.starts_with(kw)
                && lower[kw.len()..]
                    .chars()
                    .next()
                    .is_none_or(|c| c.is_whitespace() || c == '(')
        };
        let active = stack.last().is_none_or(|f| f.current_active);
        if skip_subckt_bodies && is_card(".subckt") {
            subckt_depth += 1;
            if active {
                out.push((*line_no, line.clone()));
            }
            continue;
        }
        if skip_subckt_bodies && is_card(".ends") {
            subckt_depth = subckt_depth.saturating_sub(1);
            if active {
                out.push((*line_no, line.clone()));
            }
            continue;
        }
        if skip_subckt_bodies && subckt_depth > 0 {
            if active {
                out.push((*line_no, line.clone()));
            }
            continue;
        }

        if is_card(".if") {
            let cond_str = line[3..].trim();
            let cond_val = if active {
                if cond_str.is_empty() {
                    return Err(SimError::ParseError {
                        line: *line_no,
                        message: "`.if` requires a condition expression".to_string(),
                    });
                }
                let v = crate::expr::eval(cond_str, scope).map_err(|e| SimError::ParseError {
                    line: *line_no,
                    message: format!("`.if` condition `{cond_str}`: {e}"),
                })?;
                v != 0.0
            } else {
                false
            };
            stack.push(IfFrame {
                line: *line_no,
                parent_active: active,
                any_taken: cond_val,
                current_active: active && cond_val,
                seen_else: false,
            });
            continue;
        }
        if is_card(".elseif") || is_card(".elif") {
            let kw_len = if is_card(".elseif") { 7 } else { 5 };
            let Some(frame) = stack.last_mut() else {
                return Err(SimError::ParseError {
                    line: *line_no,
                    message: "`.elseif` without a matching `.if`".to_string(),
                });
            };
            if frame.seen_else {
                return Err(SimError::ParseError {
                    line: *line_no,
                    message: "`.elseif` cannot appear after `.else`".to_string(),
                });
            }
            if frame.parent_active && !frame.any_taken {
                let cond_str = line[kw_len..].trim();
                let v = crate::expr::eval(cond_str, scope).map_err(|e| SimError::ParseError {
                    line: *line_no,
                    message: format!("`.elseif` condition `{cond_str}`: {e}"),
                })?;
                let take = v != 0.0;
                frame.current_active = take;
                frame.any_taken = take;
            } else {
                frame.current_active = false;
            }
            continue;
        }
        if is_card(".else") {
            let Some(frame) = stack.last_mut() else {
                return Err(SimError::ParseError {
                    line: *line_no,
                    message: "`.else` without a matching `.if`".to_string(),
                });
            };
            if frame.seen_else {
                return Err(SimError::ParseError {
                    line: *line_no,
                    message: "duplicate `.else` inside `.if` block".to_string(),
                });
            }
            frame.seen_else = true;
            frame.current_active = frame.parent_active && !frame.any_taken;
            if frame.current_active {
                frame.any_taken = true;
            }
            continue;
        }
        if is_card(".endif") {
            if stack.pop().is_none() {
                return Err(SimError::ParseError {
                    line: *line_no,
                    message: "`.endif` without a matching `.if`".to_string(),
                });
            }
            continue;
        }
        if active {
            out.push((*line_no, line.clone()));
        }
    }
    if let Some(open) = stack.first() {
        return Err(SimError::ParseError {
            line: open.line,
            message: "`.if` block has no matching `.endif`".to_string(),
        });
    }
    Ok(out)
}

#[derive(Clone, Debug, Default)]
struct CompactModelCards {
    exact: FxHashMap<String, (usize, String)>,
    bins: FxHashMap<String, Vec<(String, [f64; 4])>>,
}

impl CompactModelCards {
    fn insert(&mut self, line_no: usize, line: String) {
        let Some(name) = line.split_whitespace().nth(1).map(str::to_ascii_lowercase) else {
            return;
        };
        if bsim_level(&line).is_some() {
            if let Some((base, suffix)) = name.rsplit_once('.') {
                if suffix.parse::<u32>().is_ok() {
                    let params = FxHashMap::default();
                    let dimensions = ["lmin", "lmax", "wmin", "wmax"].map(|key| {
                        card_field(&line, key).and_then(|v| parse_spice_number(v, &params))
                    });
                    if let [Some(lmin), Some(lmax), Some(wmin), Some(wmax)] = dimensions {
                        self.bins
                            .entry(base.to_string())
                            .or_default()
                            .push((name.clone(), [lmin, lmax, wmin, wmax]));
                    }
                }
            }
        }
        self.exact.insert(name, (line_no, line));
    }

    fn select(
        &self,
        name: &str,
        geometry: impl FnOnce() -> Option<(f64, f64)>,
    ) -> Result<Option<&(usize, String)>, String> {
        if let Some(card) = self.exact.get(name) {
            return Ok(Some(card));
        }
        let Some(bins) = self.bins.get(name) else {
            return Ok(None);
        };
        let (l, w) =
            geometry().ok_or_else(|| format!("model `{name}` needs L and W to select a bin"))?;
        let in_range = |x: f64, lo: f64, hi: f64| {
            (x - lo).abs() < 1e-9 || (x - hi).abs() < 1e-9 || (lo < x && x < hi)
        };
        // ngspice searches bins in reverse declaration order, including a 1 nm fit tolerance.
        for (bin, [lmin, lmax, wmin, wmax]) in bins.iter().rev() {
            if in_range(l, *lmin, *lmax) && in_range(w, *wmin, *wmax) {
                return Ok(self.exact.get(bin));
            }
        }
        Err(format!("model `{name}` has no bin for L={l:e}, W={w:e}"))
    }
}

fn card_field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let mut tokens = line
        .split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | ',' | '='))
        .filter(|s| !s.is_empty())
        .skip(3);
    tokens.find(|s| s.eq_ignore_ascii_case(key))?;
    tokens.next()
}

fn card_model_type(line: &str) -> Option<&str> {
    line.split_whitespace().nth(2)?.split('(').next()
}

fn bsim_level(line: &str) -> Option<u32> {
    let kind = card_model_type(line)?;
    if !kind.eq_ignore_ascii_case("nmos") && !kind.eq_ignore_ascii_case("pmos") {
        return None;
    }
    let level: f64 = card_field(line, "level")?.parse().ok()?;
    match level {
        8.0 | 49.0 | 14.0 | 54.0 => Some(level as u32),
        _ => None,
    }
}

fn needs_instance_model_scope(line: &str) -> bool {
    let Some(kind) = card_model_type(line) else {
        return false;
    };
    line.contains(['{', '\''])
        || bsim_level(line).is_some()
        || !matches!(
            kind.to_ascii_lowercase().as_str(),
            "d" | "r"
                | "c"
                | "nmos"
                | "pmos"
                | "npn"
                | "pnp"
                | "njf"
                | "pjf"
                | "nmf"
                | "pmf"
                | "sw"
                | "csw"
                | "ltra"
                | "l"
                | "urc"
                | "vdmos"
                | "txl"
                | "cpl"
        )
}

#[derive(Default)]
struct ExpandedDeck {
    instance_pins: Vec<crate::rf::InstancePins>,
    parallel_weights: std::collections::BTreeMap<String, f64>,
    lines: Vec<(usize, String)>,
    models: Vec<(usize, String)>,
}

/// One level of the explicit hierarchy stack used by [`expand_subcircuits`].
struct ExpandFrame<'a> {
    /// Lower-case subcircuit name (empty for the top level).
    name: &'a str,
    lines: std::borrow::Cow<'a, [(usize, String)]>,
    models: &'a CompactModelCards,
    next: usize,
    /// Re-enter the definition with a fresh name for each independent cell.
    copies: usize,
    copy: usize,
    prefix_len: usize,
    weight: f64,
    prefix: String,
    port_map: FxHashMap<String, String>,
    /// Parameters of this instance and of the instances around it (looked up before the circuit-wide ones).
    locals: FxHashMap<String, f64>,
}

fn expansion_limit(
    resource: &'static str,
    requested: String,
    limit: String,
    hint: &str,
) -> SimError {
    SimError::ResourceLimit {
        resource,
        requested,
        limit,
        hint: hint.to_string(),
    }
}

/// Evaluate *value fields* before discarding the local scope. Keep node
/// names and model names untouched, even when they shadow parameters.
fn passive_fields(line: &str, scope: crate::expr::Scope<'_>) -> Result<Option<String>, String> {
    let tokens: Vec<_> = line.split_whitespace().collect();
    if tokens.len() < 4 {
        return Ok(None);
    }
    let start = 3 + assignment_start(&tokens[3..]);
    let mut fields = tokens[..start].join(" ");
    if let Some(v) = scope
        .lookup(&tokens[3].to_ascii_lowercase())
        .filter(|_| start > 3)
    {
        fields = format!(
            "{} {v:e} {}",
            tokens[..3].join(" "),
            tokens[4..start].join(" ")
        );
    }
    if start == tokens.len() {
        return Ok(Some(fields));
    }
    for (key, expr) in crate::expr::split_assignments(&tokens[start..].join(" "))? {
        // Preserve the usual numeric suffix diagnostics on plain literals.
        let value = if expr.parse::<f64>().is_ok() {
            expr
        } else if let Ok(value) = crate::expr::eval(&expr, scope) {
            format!("{value:e}")
        } else if matches!(
            key.as_str(),
            "r" | "l" | "c" | "m" | "w" | "scale" | "ic" | "tc1" | "tc2"
        ) {
            return Err(format!("invalid {key} expression `{expr}`"));
        } else {
            expr
        };
        fields.push_str(&format!(" {key}={value}"));
    }
    Ok(Some(fields))
}

/// Flattens `X` instances depth-first with an explicit stack (same card order as plain recursion).
///
/// * every `{...}` / `'...'` expression of a flattened card is evaluated in the scope of its instance (the
///   instance's `name=value` overrides, the `PARAMS:` defaults of the definition and its `.param` cards, the
///   instances around it, then the circuit-wide `.param` values) and replaced by its value;
/// * a subcircuit instantiating itself, directly or through other subcircuits, is refused with the cycle
///   spelled out;
/// * `limits.max_subckt_depth`, `limits.max_expanded_cards` (instance + element cards visited) and
///   `limits.max_expanded_bytes` (flattened text) are enforced while expanding.
#[allow(clippy::too_many_arguments)]
fn expand_subcircuits(
    top_lines: &[(usize, String)],
    subckts: &FxHashMap<String, SubcktDef>,
    compact_models: &CompactModelCards,
    scope: crate::expr::Scope<'_>,
    global_nodes: &FxHashSet<String>,
    limits: &ResourceLimits,
    mos_geometry: MosGeometryOptions,
    weighted: &std::collections::BTreeSet<String>,
    change: Option<(&str, &str, f64)>,
) -> SimResult<ExpandedDeck> {
    let crate::expr::Scope { globals, funcs, .. } = scope;
    let mut out = ExpandedDeck {
        lines: Vec::with_capacity(top_lines.len()),
        ..ExpandedDeck::default()
    };
    let mut specialized = FxHashMap::<String, String>::default();
    let mut cards = 0usize;
    let mut bytes = 0usize;
    let mut active: FxHashSet<&str> = FxHashSet::default();
    let mut stack: Vec<ExpandFrame> = vec![ExpandFrame {
        name: "",
        lines: std::borrow::Cow::Borrowed(top_lines),
        models: compact_models,
        next: 0,
        prefix: String::new(),
        copies: 1,
        copy: 1,
        prefix_len: 0,
        weight: 1.0,
        port_map: FxHashMap::default(),
        locals: FxHashMap::default(),
    }];

    while let Some(frame) = stack.last_mut() {
        let Some((line_no, raw_line)) = frame.lines.get(frame.next).cloned() else {
            if frame.copy < frame.copies && !frame.lines.is_empty() {
                frame.copy += 1;
                frame.next = 0;
                frame.prefix.truncate(frame.prefix_len);
                frame.prefix.push_str(&format!("#{}", frame.copy));
                continue;
            }
            if let Some(done) = stack.pop() {
                active.remove(done.name);
            }
            continue;
        };
        let line_no = &line_no;
        let raw_line = &raw_line;
        frame.next += 1;
        let frame = stack.last().expect("nonempty expansion stack");
        cards += 1;
        if cards > limits.max_expanded_cards {
            return Err(expansion_limit(
                "expanded_cards",
                format!(
                    "more than {} flattened cards (stopped at line {line_no}, depth {})",
                    limits.max_expanded_cards,
                    stack.len() - 1
                ),
                format!("{} cards (max_expanded_cards)", limits.max_expanded_cards),
                "the hierarchy flattens to more cards than the budget; reduce the fan-out or raise --max-expanded-cards",
            ));
        }
        let first_char = raw_line.as_bytes()[0].to_ascii_uppercase();
        if !frame.name.is_empty() && first_char == b'.' {
            let lower = raw_line.to_ascii_lowercase();
            // `.param` cards of a definition were evaluated when the instance was entered
            if lower.starts_with(".param") {
                continue;
            }
        }
        let scope = crate::expr::Scope {
            globals,
            locals: Some(&frame.locals),
            funcs,
        };
        let substituted;
        let line: &String = if raw_line.contains(['{', '\'']) && !is_verbatim_card(raw_line) {
            substituted =
                crate::expr::substitute(raw_line, scope).map_err(|e| SimError::ParseError {
                    line: *line_no,
                    message: format!("{e} in `{}`", clip(raw_line)),
                })?;
            &substituted
        } else {
            raw_line
        };
        let evaluated;
        let line = if matches!(first_char, b'R' | b'C' | b'L')
            && (!frame.locals.is_empty() || line.contains('='))
        {
            evaluated = passive_fields(line, scope).map_err(|message| SimError::ParseError {
                line: *line_no,
                message,
            })?;
            evaluated.as_ref().unwrap_or(line)
        } else {
            line
        };
        if first_char == b'X' {
            let toks: Vec<&str> = line.split_whitespace().collect();
            let inst_name = toks[0];
            let rest = &toks[1..];
            let k = assignment_start(rest);
            if k == 0 {
                return Err(SimError::ParseError {
                    line: *line_no,
                    message: "Invalid X subcircuit instance card: no subcircuit name".to_string(),
                });
            }
            let sub_name = rest[k - 1].to_ascii_lowercase();
            let actual_nodes = &rest[..k - 1];
            let mut overrides =
                parse_param_list(&rest[k..].join(" ")).map_err(|message| SimError::ParseError {
                    line: *line_no,
                    message: format!("{inst_name}: {message}"),
                })?;
            let (sub_key, sub) =
                subckts
                    .get_key_value(&sub_name)
                    .ok_or_else(|| SimError::ParseError {
                        line: *line_no,
                        message: format!("Unknown subcircuit `{sub_name}`"),
                    })?;
            if actual_nodes.len() != sub.ports.len() {
                return Err(SimError::ParseError {
                    line: *line_no,
                    message: format!(
                        "Subcircuit `{sub_name}` expects {} ports, got {}",
                        sub.ports.len(),
                        actual_nodes.len()
                    ),
                });
            }
            let new_prefix = if frame.prefix.is_empty() {
                inst_name.to_string()
            } else {
                format!("{}.{inst_name}", frame.prefix)
            };
            let mut child_map = FxHashMap::default();
            for (formal, actual) in sub.ports.iter().zip(actual_nodes.iter()) {
                let mapped_actual = map_subckt_node(actual, &frame.prefix, &frame.port_map);
                child_map.insert(formal.to_ascii_lowercase(), mapped_actual);
            }
            if let Some((_, key, value)) =
                change.filter(|(name, _, _)| new_prefix.eq_ignore_ascii_case(name))
            {
                overrides.retain(|(p, _)| !p.eq_ignore_ascii_case(key));
                overrides.push((key.to_ascii_lowercase(), format!("{value:e}")));
            }
            let mut parameters = std::collections::BTreeMap::new();
            out.instance_pins.push(crate::rf::InstancePins {
                parameters: Default::default(),
                multiplier: 1.,
                name: new_prefix.clone(),
                model: sub_name.clone(),
                pins: sub
                    .ports
                    .iter()
                    .map(|pin| child_map[&pin.to_ascii_lowercase()].clone())
                    .collect(),
            });
            // `.global` nodes keep their name at every level
            for g in global_nodes {
                child_map
                    .entry(g.clone())
                    .or_insert_with(|| frame.port_map.get(g).unwrap_or(g).clone());
            }
            let (locals, multiplier) = instance_scope(
                sub,
                &overrides,
                &frame.locals,
                globals,
                funcs,
                &mut parameters,
            )
            .map_err(|message| SimError::ParseError {
                line: *line_no,
                message: format!("{inst_name} (`{sub_name}`): {message}"),
            })?;

            let pins = out.instance_pins.last_mut().unwrap();
            pins.parameters = parameters;
            pins.multiplier = multiplier;
            if active.contains(sub_key.as_str()) {
                let first = stack
                    .iter()
                    .position(|f| f.name == sub_key.as_str())
                    .unwrap_or(0);
                let mut chain: Vec<&str> = stack[first..].iter().map(|f| f.name).collect();
                chain.push(sub_key.as_str());
                return Err(SimError::ParseError {
                    line: *line_no,
                    message: format!(
                        "Recursive subcircuit instantiation `{}` (instance `{inst_name}`): the expansion would never terminate",
                        chain.join(" -> ")
                    ),
                });
            }
            let child_depth = stack.len();
            if child_depth > limits.max_subckt_depth {
                return Err(expansion_limit(
                    "subckt_depth",
                    format!(
                        "instantiation depth {child_depth} (instance `{inst_name}` of `{sub_name}`, line {line_no}) exceeds the limit"
                    ),
                    format!("{} levels (max_subckt_depth)", limits.max_subckt_depth),
                    "flatten the hierarchy or raise --max-subckt-depth",
                ));
            }
            active.insert(sub_key.as_str());
            let has_if = sub.lines.iter().any(|(_, l)| {
                let lw = l.to_ascii_lowercase();
                lw.starts_with(".if")
                    && lw[3..]
                        .chars()
                        .next()
                        .is_none_or(|c| c.is_whitespace() || c == '(')
            });
            let child_lines = if has_if {
                let c_scope = crate::expr::Scope {
                    globals,
                    locals: Some(&locals),
                    funcs,
                };
                std::borrow::Cow::Owned(filter_conditionals(&sub.lines, c_scope, false)?)
            } else {
                std::borrow::Cow::Borrowed(sub.lines.as_slice())
            };
            // Independent copies preserve hidden state (especially a VBIC
            // thermal node) and independent noise sources. For non-integral
            // multiplicities or large arrays, use one representative cell:
            // a 0 V probe fixes each terminal voltage and a CCCS mirrors the
            // remaining (m-1)*I. All device/charge equations stay per cell.
            let mut weight = frame.weight;
            let copies = if multiplier.fract() == 0.0
                && multiplier <= 64.0
                && !weighted.contains(&new_prefix)
            {
                multiplier as usize
            } else {
                weight *= multiplier;
                if !weight.is_finite() || weight <= 0.0 {
                    return Err(SimError::ParseError {
                        line: *line_no,
                        message: "subcircuit multiplier overflow or underflow".into(),
                    });
                }
                let mut terminals: Vec<_> = child_map.iter_mut().collect();
                terminals.sort_by_key(|(name, _)| *name);
                for (idx, (_, external)) in terminals.into_iter().enumerate() {
                    if external == "0" {
                        continue;
                    }
                    let private = format!("{new_prefix}.#pin{idx}");
                    let probe = format!("V#sense{idx}_{new_prefix}");
                    let cards_to_add = [
                        format!("{probe} {external} {private} 0"),
                        format!(
                            "F#copy{idx}_{new_prefix} {external} 0 {probe} {:e}",
                            multiplier - 1.0
                        ),
                    ];
                    for card in cards_to_add {
                        cards += 1;
                        bytes = bytes.saturating_add(card.len());
                        if cards > limits.max_expanded_cards || bytes > limits.max_expanded_bytes {
                            return Err(expansion_limit(
                                "subcircuit multiplier",
                                format!("{cards} cards, {bytes} bytes"),
                                format!(
                                    "{} cards, {} bytes",
                                    limits.max_expanded_cards, limits.max_expanded_bytes
                                ),
                                "reduce hierarchy size or raise expansion budgets",
                            ));
                        }
                        out.lines.push((*line_no, card));
                    }
                    *external = private;
                }
                1
            };
            stack.push(ExpandFrame {
                name: sub_key.as_str(),
                lines: child_lines,
                models: &sub.models,
                next: 0,
                copies,
                copy: 1,
                prefix_len: new_prefix.len(),
                weight,
                prefix: new_prefix,
                port_map: child_map,
                locals,
            });
        } else {
            let text = if frame.prefix.is_empty() && compact_models.exact.is_empty() {
                line.clone()
            } else {
                let toks: Vec<&str> = line.split_whitespace().collect();
                let model_count = out.models.len();
                let model = specialize_model(
                    &toks,
                    &stack,
                    scope,
                    mos_geometry,
                    &mut specialized,
                    &mut out,
                )
                .map_err(|message| SimError::ParseError {
                    line: *line_no,
                    message,
                })?;
                for (_, model_card) in &out.models[model_count..] {
                    bytes = bytes.saturating_add(model_card.len());
                }
                if frame.prefix.is_empty() && model.is_none() {
                    line.clone()
                } else {
                    rewrite_instance_line(line, &toks, frame, scope, model)
                }
            };
            bytes = bytes.saturating_add(text.len());
            if bytes > limits.max_expanded_bytes {
                return Err(expansion_limit(
                    "expanded_bytes",
                    format!(
                        "more than {} bytes of flattened netlist text (stopped at line {line_no})",
                        limits.max_expanded_bytes
                    ),
                    format!("{} bytes (max_expanded_bytes)", limits.max_expanded_bytes),
                    "flattened instance names grow with the nesting depth; reduce depth or raise --max-expanded-mib",
                ));
            }
            if frame.weight != 1.0 && first_char != b'.' {
                if let Some(name) = text.split_whitespace().next() {
                    out.parallel_weights.insert(name.to_string(), frame.weight);
                }
            }
            out.lines.push((*line_no, text));
        }
    }
    Ok(out)
}

fn assignment_start(toks: &[&str]) -> usize {
    let start = param_list_start(toks);
    if start > 0 && toks.get(start).is_some_and(|s| s.starts_with('=')) {
        start - 1
    } else {
        start
    }
}

fn model_position(toks: &[&str]) -> Option<usize> {
    let lead = toks.first()?.as_bytes()[0].to_ascii_uppercase();
    let index = match lead {
        b'M' | b'S' | b'O' => 5,
        b'N' => assignment_start(toks).checked_sub(1)?,
        b'Q' => {
            let end = assignment_start(toks);
            if end >= 7 && parse_spice_number(toks[6], &FxHashMap::default()).is_none() {
                6
            } else if end >= 6 && parse_spice_number(toks[5], &FxHashMap::default()).is_none() {
                5
            } else {
                4
            }
        }
        b'J' | b'Z' | b'W' => 4,
        b'D' | b'R' | b'C' => 3,
        _ => return None,
    };
    (index >= 2 && index < toks.len()).then_some(index)
}

fn specialize_model(
    toks: &[&str],
    stack: &[ExpandFrame<'_>],
    scope: crate::expr::Scope<'_>,
    mos_geometry: MosGeometryOptions,
    specialized: &mut FxHashMap<String, String>,
    out: &mut ExpandedDeck,
) -> Result<Option<(usize, String)>, String> {
    let Some(index) = model_position(toks) else {
        return Ok(None);
    };
    let name = toks[index].to_ascii_lowercase();
    let geometry = || {
        let params = scan_key_values(&toks[index + 1..].join(" "), scope.globals);
        let get = |key| {
            let param = params.iter().rev().find(|p| p.key == key)?;
            scope.lookup(&param.raw.to_ascii_lowercase()).or(param.val)
        };
        let width_per_finger = get("wnflag").map_or(mos_geometry.width_per_finger, |n| n != 0.0);
        let fingers = if width_per_finger {
            get("nf").unwrap_or(1.0)
        } else {
            1.0
        };
        Some((
            get("l")? * mos_geometry.scale,
            get("w")? / fingers * mos_geometry.scale,
        ))
    };
    for frame in stack.iter().rev() {
        let Some((line_no, card)) = frame.models.select(&name, geometry)? else {
            continue;
        };
        let scope = crate::expr::Scope {
            locals: Some(&frame.locals),
            ..scope
        };
        let evaluated =
            crate::expr::substitute(card, scope).map_err(|e| format!("{e} in `{}`", clip(card)))?;
        if let Some(model) = specialized.get(&evaluated) {
            return Ok(Some((index, model.clone())));
        }
        let head = evaluated.split_whitespace().next().unwrap();
        let rest = evaluated[head.len()..].trim_start();
        let declared_name = rest.split_whitespace().next().unwrap();
        let model = if frame.prefix.is_empty() {
            declared_name.to_ascii_lowercase()
        } else {
            format!("{}.{declared_name}", frame.prefix).to_ascii_lowercase()
        };
        let type_and_params = &rest[declared_name.len()..];
        out.models
            .push((*line_no, format!(".model {model}{type_and_params}")));
        specialized.insert(evaluated, model.clone());
        return Ok(Some((index, model)));
    }
    Ok(None)
}

/// Cards whose text is not an expression context (file names and similar may contain quotes or braces).
fn is_verbatim_card(line: &str) -> bool {
    let lower = line.trim_start().to_ascii_lowercase();
    [
        ".meas", ".include", ".inc", ".lib", ".title", ".save", ".print", ".plot", ".probe",
        ".control",
    ]
    .iter()
    .any(|kw| lower.starts_with(kw))
}

/// Parameter values inside one instance of `sub`: the enclosing instances' values, then the definition's
/// `PARAMS:` defaults replaced by the instance overrides (evaluated in the enclosing scope), then the `.param`
/// cards of the definition body.
fn instance_scope(
    sub: &SubcktDef,
    overrides: &[(String, String)],
    outer: &FxHashMap<String, f64>,
    globals: &FxHashMap<String, f64>,
    funcs: &FxHashMap<String, crate::expr::FuncDef>,
    parameters: &mut std::collections::BTreeMap<String, f64>,
) -> Result<(FxHashMap<String, f64>, f64), String> {
    let mut defaults = sub.params.clone();
    for (_, line) in &sub.lines {
        if let Some(key) = line
            .split_whitespace()
            .next()
            .filter(|key| key.eq_ignore_ascii_case(".param") || key.eq_ignore_ascii_case(".params"))
        {
            defaults.extend(crate::expr::split_assignments(&line[key.len()..])?);
        }
    }
    if defaults.is_empty() && overrides.is_empty() {
        return Ok((outer.clone(), 1.0));
    }
    let mut table = outer.clone();
    let outer_scope = crate::expr::Scope {
        globals,
        locals: Some(outer),
        funcs,
    };
    let mut given: FxHashSet<&str> = FxHashSet::default();
    let mut multiplier = 1.0;
    for (name, expr) in overrides {
        if !defaults.iter().any(|(p, _)| p == name) {
            // An explicitly declared m remains an ordinary user parameter.
            if name == "m" {
                multiplier = crate::expr::eval(expr, outer_scope)?;
                if multiplier <= 0.0 || !multiplier.is_finite() {
                    return Err("m must be finite and positive".into());
                }
                continue;
            }
            return Err(format!("`{name}` is not a parameter of the subcircuit"));
        }
        let v = crate::expr::eval(expr, outer_scope).map_err(|e| format!("{name}={expr}: {e}"))?;
        table.insert(name.clone(), v);
        given.insert(name.as_str());
    }
    for (p, _) in &defaults {
        parameters.insert(p.clone(), 0.);
    }
    defaults.retain(|(p, _)| !given.contains(p.as_str()));
    let failed = crate::expr::resolve_params_in(&defaults, &mut table, Some(globals), funcs);
    if let Some((name, reason)) = failed.first() {
        return Err(format!("parameter `{name}`: {reason}"));
    }
    for (p, value) in parameters {
        *value = table[p];
    }
    Ok((table, multiplier))
}

fn map_subckt_node(raw: &str, prefix: &str, port_map: &FxHashMap<String, String>) -> String {
    let key = raw.to_ascii_lowercase();
    if key == "0" || (key == "gnd" && !port_map.contains_key(&key)) {
        return "0".to_string();
    }
    if let Some(mapped) = port_map.get(&key) {
        return mapped.clone();
    }
    if prefix.is_empty() {
        raw.to_string()
    } else {
        format!("{prefix}.{raw}")
    }
}

fn rewrite_instance_line(
    line: &str,
    toks: &[&str],
    frame: &ExpandFrame<'_>,
    scope: crate::expr::Scope<'_>,
    model: Option<(usize, String)>,
) -> String {
    if toks.is_empty() {
        return String::new();
    }
    let prefix = &frame.prefix;
    let port_map = &frame.port_map;
    let lead = toks[0].as_bytes()[0].to_ascii_uppercase();
    let model_index = model_position(toks).unwrap_or(0);
    // positions of the nodes and of the names of other elements (prefixed like the element names)
    let poly = matches!(lead, b'G' | b'E')
        .then(|| poly_dimension(toks))
        .flatten();
    let (nodes, refs): (&[usize], &[usize]) = match (lead, poly) {
        (_, Some((_, 4))) => (&[1, 2, 4, 5], &[]),
        (_, Some(_)) => (&[1, 2, 5, 6], &[]),
        (b'R' | b'C' | b'L' | b'V' | b'I' | b'D' | b'B' | b'P', _) => (&[1, 2], &[]),
        (b'J' | b'Z' | b'Q', _) => (&[1, 2, 3], &[]),
        (b'G' | b'E' | b'M' | b'S' | b'T' | b'O', _) => (&[1, 2, 3, 4], &[]),
        (b'F' | b'H' | b'W', _) => (&[1, 2], &[3]),
        (b'K', _) => (&[], &[1, 2]),
        (b'N' | b'Y', _) => (&[], &[]),
        _ => return line.to_string(),
    };
    let y_node_end = if lead == b'Y' {
        assignment_start(toks)
    } else {
        0
    };
    let mut parts = Vec::with_capacity(toks.len());
    parts.push(if prefix.is_empty() {
        toks[0].to_string()
    } else {
        format!("{}_{prefix}", toks[0])
    });
    for (idx, tok) in toks.iter().enumerate().skip(1) {
        if let Some((_, name)) = model.as_ref().filter(|(at, _)| *at == idx) {
            parts.push(name.clone());
        } else if nodes.contains(&idx)
            || (matches!(lead, b'N' | b'Q') && idx < model_index)
            || (lead == b'Y' && idx < y_node_end)
        {
            parts.push(map_subckt_node(tok, prefix, port_map));
        } else if !prefix.is_empty() && refs.contains(&idx) {
            parts.push(format!("{tok}_{prefix}"));
        } else if !frame.locals.is_empty()
            && matches!(lead, b'M' | b'N' | b'Q')
            && idx > model_index
        {
            // PDK wrappers use bare parameter names as well as bracketed expressions.
            if let Some((key, value)) = tok.split_once('=') {
                if let Some(v) = scope.lookup(&value.to_ascii_lowercase()) {
                    parts.push(format!("{key}={v:e}"));
                    continue;
                }
            } else if toks[idx - 1].ends_with('=') {
                if let Some(v) = scope.lookup(&tok.to_ascii_lowercase()) {
                    parts.push(format!("{v:e}"));
                    continue;
                }
            }
            parts.push((*tok).to_string());
        } else {
            parts.push((*tok).to_string());
        }
    }
    parts.join(" ")
}

/// Scans `key=value` / `key = value` pairs of a card (parentheses and commas count as blanks).
fn scan_key_values(text: &str, params: &FxHashMap<String, f64>) -> Vec<KvPair> {
    let cleaned = text.replace(['(', ')', ','], " ");
    let toks: Vec<&str> = cleaned.split_whitespace().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        if let Some((k, v)) = toks[i].split_once('=') {
            if !v.is_empty() {
                out.push(KvPair {
                    key: k.trim().to_ascii_lowercase(),
                    raw: v.to_string(),
                    val: parse_spice_number(v, params),
                });
            } else if i + 1 < toks.len() {
                let val = parse_spice_number(toks[i + 1], params);
                out.push(KvPair {
                    key: k.trim().to_ascii_lowercase(),
                    raw: toks[i + 1].to_string(),
                    val,
                });
                if val.is_some() {
                    i += 1;
                }
            } else {
                out.push(KvPair {
                    key: k.trim().to_ascii_lowercase(),
                    raw: String::new(),
                    val: None,
                });
            }
        } else if i + 2 < toks.len() && toks[i + 1] == "=" {
            let val = parse_spice_number(toks[i + 2], params);
            out.push(KvPair {
                key: toks[i].trim().to_ascii_lowercase(),
                raw: toks[i + 2].to_string(),
                val,
            });
            if val.is_some() {
                i += 2;
            }
        }
        i += 1;
    }
    out
}

fn kv_map(pairs: &[KvPair]) -> FxHashMap<String, f64> {
    let mut kv = FxHashMap::default();
    for p in pairs {
        if let Some(v) = p.val {
            kv.insert(p.key.clone(), v);
        }
    }
    kv
}

fn extract_key_values(text: &str, params: &FxHashMap<String, f64>) -> FxHashMap<String, f64> {
    kv_map(&scan_key_values(text, params))
}

fn parse_model_card(
    line_no: usize,
    line: &str,
    netlist: &mut Netlist,
    osdi_modules: &rustc_hash::FxHashSet<String>,
    sink: &mut DiagSink,
) -> SimResult<()> {
    let normalized = line.replace('(', " ( ").replace(')', " ) ");
    let toks: Vec<&str> = normalized.split_whitespace().collect();
    if toks.len() < 3 {
        return Err(SimError::ParseError {
            line: line_no,
            message: "Invalid .model syntax".to_string(),
        });
    }
    let mname = toks[1].to_ascii_lowercase();
    let mtype = toks[2].to_ascii_uppercase();
    let pairs = scan_key_values(line, &netlist.params);
    let mut kv = kv_map(&pairs);

    // The device equations come from the caller's OpenVAF library. Preserve the foundry
    // parameters and select the model card in the SPICE reader, before passing it to OSDI.
    let bsim_module = match bsim_level(line) {
        Some(8 | 49) => osdi_modules.get("bsim3_va"),
        Some(14 | 54) => osdi_modules.get("bsim4va"),
        _ => None,
    };
    if let Some(module) = bsim_module {
        kv.insert("type".to_string(), if mtype == "PMOS" { -1.0 } else { 1.0 });
        kv.entry("tnom".to_string())
            .or_insert(netlist.tnom.unwrap_or(crate::temperature::DEFAULT_TEMP_C));
        for key in ["level", "lmin", "lmax", "wmin", "wmax"] {
            kv.remove(key);
        }
        if let Some(value) = kv.get_mut("binunit") {
            // Both implementations use SI size coefficients for every setting other than 1.
            *value = u8::from(*value == 1.0).into();
        }
        if module == "bsim4va" {
            // Native BSIM4 cards use the separate NOFF/VOFFCV C-V expression
            // by default (always in 4.5). The Verilog-A port defaults to 1.
            kv.entry("cvchargemod".to_string()).or_insert(0.0);
        }
        netlist.osdi_models.insert(
            mname,
            OsdiModelCard {
                name: toks[1].to_string(),
                module_name: module.clone(),
                params: kv,
            },
        );
        return Ok(());
    }

    // OpenVAF VBIC 1.3 compact model (`level=9` NPN/PNP mapped to loaded `vbic13_5t`/`vbic13_4t`).
    let vbic_module = if (mtype == "NPN" || mtype == "PNP")
        && kv.get("level").is_some_and(|&lvl| (lvl - 9.0).abs() < 0.1)
    {
        osdi_modules
            .get("vbic13_5t")
            .or_else(|| osdi_modules.get("vbic13_4t"))
            .or_else(|| osdi_modules.get("vbic13"))
    } else {
        None
    };
    if let Some(module) = vbic_module {
        kv.insert("type".to_string(), if mtype == "PNP" { -1.0 } else { 1.0 });
        kv.entry("tnom".to_string())
            .or_insert(netlist.tnom.unwrap_or(crate::temperature::DEFAULT_TEMP_C));
        kv.remove("level");
        netlist.osdi_models.insert(
            mname,
            OsdiModelCard {
                name: toks[1].to_string(),
                module_name: module.clone(),
                params: kv,
            },
        );
        return Ok(());
    }

    if mtype == "D" {
        let mut model = DiodeModelParams {
            name: toks[1].to_string(),
            ..Default::default()
        };
        if let Some(&v) = kv.get("is") {
            model.is = v;
        }
        if let Some(&v) = kv.get("n") {
            model.n = v;
        }
        if let Some(&v) = kv.get("rs") {
            model.rs = v;
        }
        if let Some(&v) = kv.get("cjo").or_else(|| kv.get("cj0")) {
            model.cjo = v;
        }
        if let Some(&v) = kv.get("vj") {
            model.vj = v;
        }
        if let Some(&v) = kv.get("m") {
            model.m = v;
        }
        if let Some(&v) = kv.get("tt") {
            model.tt = v;
        }
        model.jsw = kv.get("jsw").copied().unwrap_or_default();
        model.ns = kv.get("ns").copied();
        model.cjp = kv.get("cjp").copied().unwrap_or_default();
        model.php = kv.get("php").copied();
        model.mjsw = kv.get("mjsw").copied();
        model.eg = kv.get("eg").copied();
        model.xti = kv.get("xti").copied();
        model.tnom = kv.get("tnom").copied();
        // BV = 0 means no breakdown (SPICE); IKF = 0 no knee; ISR = 0 no recombination current
        model.bv = kv.get("bv").copied().filter(|&v| v > 0.0);
        model.ibv = kv.get("ibv").copied();
        model.ikf = kv.get("ikf").copied().filter(|&v| v > 0.0);
        model.isr = kv.get("isr").copied().filter(|&v| v > 0.0);
        model.nr = kv.get("nr").copied();
        model.fc = kv.get("fc").copied();
        audit_model_params(toks[1], "D", &pairs, &netlist.params, line_no, sink);
        netlist.diode_models.insert(mname, model);
    } else if mtype == "NMOS" || mtype == "PMOS" {
        let mos_type = if mtype == "PMOS" {
            MosfetType::Pmos
        } else {
            MosfetType::Nmos
        };
        let mut model = MosfetModelParams {
            name: toks[1].to_string(),
            mos_type,
            ..Default::default()
        };
        if let Some(&v) = kv.get("level") {
            model.level = v as u32;
        }
        let vto = kv.get("vto").or_else(|| kv.get("vt0")).copied();
        let kp = kv.get("kp").copied();
        let gamma = kv.get("gamma").copied();
        let phi = kv.get("phi").copied();
        model.vto = vto.unwrap_or(model.vto);
        model.kp = kp.unwrap_or(model.kp);
        model.gamma = gamma.unwrap_or(model.gamma);
        model.phi = phi.unwrap_or(model.phi);
        let is_bsim1 = model.level == 4;
        model.process = MosProcess {
            tox: if is_bsim1 {
                None
            } else {
                kv.get("tox").copied().filter(|&v| v > 0.0)
            },
            uo: if is_bsim1 {
                None
            } else {
                kv.get("uo").or_else(|| kv.get("u0")).copied()
            },
            nsub: kv.get("nsub").copied().filter(|&v| v > 0.0),
            nss: kv.get("nss").copied(),
            tpg: kv.get("tpg").copied(),
            kp_given: kp.is_some(),
            vto_given: vto.is_some(),
            gamma_given: gamma.is_some(),
            phi_given: phi.is_some(),
        };
        if matches!(model.level, 2 | 3 | 4 | 6) {
            let mut adv = crate::mos_models::MosAdvModelParams::default();
            if let Some(&v) = kv.get("ucrit") {
                adv.ucrit = v;
            }
            if let Some(&v) = kv.get("uexp") {
                adv.uexp = v;
            }
            if let Some(&v) = kv.get("utra") {
                adv.utra = v;
            }
            if let Some(&v) = kv.get("vmax") {
                adv.vmax = v;
            }
            if let Some(&v) = kv.get("neff") {
                adv.neff = v;
            }
            if let Some(&v) = kv.get("xj") {
                adv.xj = v;
            }
            if let Some(&v) = kv.get("delta") {
                adv.delta = v;
            }
            if let Some(&v) = kv.get("nfs") {
                adv.nfs = v;
            }
            if let Some(&v) = kv.get("theta") {
                adv.theta = v;
            }
            if let Some(&v) = kv.get("eta") {
                adv.eta = v;
            }
            if let Some(&v) = kv.get("kappa") {
                adv.kappa = v;
            }
            if let Some(&v) = kv.get("wd") {
                adv.wd = v;
            }
            adv.lambda_given = kv.contains_key("lambda");

            // BSIM1 (LEVEL=4) parameters
            if let Some(&v) = kv.get("vfb") {
                adv.vfb = v;
            }
            if let Some(&v) = kv.get("lvfb") {
                adv.lvfb = v;
            }
            if let Some(&v) = kv.get("wvfb") {
                adv.wvfb = v;
            }
            if let Some(&v) = kv.get("lphi") {
                adv.lphi = v;
            }
            if let Some(&v) = kv.get("wphi") {
                adv.wphi = v;
            }
            if let Some(&v) = kv.get("k1") {
                adv.k1 = v;
            }
            if let Some(&v) = kv.get("lk1") {
                adv.lk1 = v;
            }
            if let Some(&v) = kv.get("wk1") {
                adv.wk1 = v;
            }
            if let Some(&v) = kv.get("k2") {
                adv.k2 = v;
            }
            if let Some(&v) = kv.get("lk2") {
                adv.lk2 = v;
            }
            if let Some(&v) = kv.get("wk2") {
                adv.wk2 = v;
            }
            if let Some(&v) = kv.get("leta") {
                adv.leta = v;
            }
            if let Some(&v) = kv.get("weta") {
                adv.weta = v;
            }
            if let Some(&v) = kv.get("x2e") {
                adv.x2e = v;
            }
            if let Some(&v) = kv.get("lx2e") {
                adv.lx2e = v;
            }
            if let Some(&v) = kv.get("wx2e") {
                adv.wx2e = v;
            }
            if let Some(&v) = kv.get("x3e") {
                adv.x3e = v;
            }
            if let Some(&v) = kv.get("lx3e") {
                adv.lx3e = v;
            }
            if let Some(&v) = kv.get("wx3e") {
                adv.wx3e = v;
            }
            if let Some(&v) = kv.get("muz") {
                adv.muz = v;
                if !kv.contains_key("mus") {
                    adv.mus = v;
                }
            }
            if let Some(&v) = kv.get("mus") {
                adv.mus = v;
            }
            if let Some(&v) = kv.get("lmus") {
                adv.lmus = v;
            }
            if let Some(&v) = kv.get("wmus") {
                adv.wmus = v;
            }
            if let Some(&v) = kv.get("x2mz").or_else(|| kv.get("x2m")) {
                adv.x2mz = v;
            }
            if let Some(&v) = kv.get("lx2mz").or_else(|| kv.get("lx2m")) {
                adv.lx2mz = v;
            }
            if let Some(&v) = kv.get("wx2mz").or_else(|| kv.get("wx2m")) {
                adv.wx2mz = v;
            }
            if let Some(&v) = kv.get("x2ms") {
                adv.x2ms = v;
            }
            if let Some(&v) = kv.get("lx2ms") {
                adv.lx2ms = v;
            }
            if let Some(&v) = kv.get("wx2ms") {
                adv.wx2ms = v;
            }
            if let Some(&v) = kv.get("x3ms") {
                adv.x3ms = v;
            }
            if let Some(&v) = kv.get("lx3ms") {
                adv.lx3ms = v;
            }
            if let Some(&v) = kv.get("wx3ms") {
                adv.wx3ms = v;
            }
            if is_bsim1 {
                if let Some(&v) = kv.get("u0").or_else(|| kv.get("uo")) {
                    adv.u0_bsim = v;
                }
                if let Some(&v) = kv.get("tox") {
                    adv.tox_bsim_um = v;
                }
            }
            if let Some(&v) = kv.get("lu0") {
                adv.lu0 = v;
            }
            if let Some(&v) = kv.get("wu0") {
                adv.wu0 = v;
            }
            if let Some(&v) = kv.get("x2u0") {
                adv.x2u0 = v;
            }
            if let Some(&v) = kv.get("lx2u0") {
                adv.lx2u0 = v;
            }
            if let Some(&v) = kv.get("wx2u0") {
                adv.wx2u0 = v;
            }
            if let Some(&v) = kv.get("u1") {
                adv.u1_bsim = v;
            }
            if let Some(&v) = kv.get("lu1") {
                adv.lu1 = v;
            }
            if let Some(&v) = kv.get("wu1") {
                adv.wu1 = v;
            }
            if let Some(&v) = kv.get("x2u1") {
                adv.x2u1 = v;
            }
            if let Some(&v) = kv.get("lx2u1") {
                adv.lx2u1 = v;
            }
            if let Some(&v) = kv.get("wx2u1") {
                adv.wx2u1 = v;
            }
            if let Some(&v) = kv.get("x3u1") {
                adv.x3u1 = v;
            }
            if let Some(&v) = kv.get("lx3u1") {
                adv.lx3u1 = v;
            }
            if let Some(&v) = kv.get("wx3u1") {
                adv.wx3u1 = v;
            }
            if let Some(&v) = kv.get("dl") {
                adv.dl_um = v;
            }
            if let Some(&v) = kv.get("dw") {
                adv.dw_um = v;
            }
            if let Some(&v) = kv.get("vdd") {
                adv.vdd = v;
            }
            if let Some(&v) = kv.get("n0") {
                adv.n0 = v;
            }
            if let Some(&v) = kv.get("ln0") {
                adv.ln0 = v;
            }
            if let Some(&v) = kv.get("wn0") {
                adv.wn0 = v;
            }
            if let Some(&v) = kv.get("nb") {
                adv.nb = v;
            }
            if let Some(&v) = kv.get("lnb") {
                adv.lnb = v;
            }
            if let Some(&v) = kv.get("wnb") {
                adv.wnb = v;
            }
            if let Some(&v) = kv.get("nd") {
                adv.nd = v;
            }
            if let Some(&v) = kv.get("lnd") {
                adv.lnd = v;
            }
            if let Some(&v) = kv.get("wnd") {
                adv.wnd = v;
            }

            // MOS6 (LEVEL=6) parameters
            if let Some(&v) = kv.get("kv") {
                adv.kv = v;
            }
            if let Some(&v) = kv.get("nv") {
                adv.nv = v;
            }
            if let Some(&v) = kv.get("kc") {
                adv.kc = v;
            }
            if let Some(&v) = kv.get("nc") {
                adv.nc = v;
            }
            if let Some(&v) = kv.get("nvth") {
                adv.nvth = v;
            }
            if let Some(&v) = kv.get("ps") {
                adv.ps = v;
            }
            if let Some(&v) = kv.get("gamma1") {
                adv.gamma1 = v;
            }
            if let Some(&v) = kv.get("sigma") {
                adv.sigma = v;
            }
            if let Some(&v) = kv.get("lambda0") {
                adv.lambda0 = v;
            }
            if let Some(&v) = kv.get("lambda1") {
                adv.lambda1 = v;
            }

            model.adv = Some(Box::new(adv));
        }
        model.parasitics = MosParasitics {
            ld: kv.get("ld").copied(),
            rd: kv.get("rd").copied(),
            rs: kv.get("rs").copied(),
            rsh: kv.get("rsh").copied(),
            is: kv.get("is").copied(),
            js: kv.get("js").copied(),
            cbd: kv.get("cbd").copied(),
            cbs: kv.get("cbs").copied(),
            cj: kv.get("cj").copied(),
            cjsw: kv.get("cjsw").copied(),
            mj: kv.get("mj").copied(),
            mjsw: kv.get("mjsw").copied(),
            pb: kv.get("pb").copied(),
            fc: kv.get("fc").copied(),
        };
        if let Some(&v) = kv.get("lambda") {
            model.lambda = v;
        }
        if let Some(&v) = kv.get("cgso") {
            model.cgso = v;
        }
        if let Some(&v) = kv.get("cgdo") {
            model.cgdo = v;
        }
        if let Some(&v) = kv.get("cgbo") {
            model.cgbo = v;
        }
        if let Some(&v) = kv.get("w") {
            model.w_default = v;
        }
        if let Some(&v) = kv.get("l") {
            model.l_default = v;
        }
        model.tnom = kv.get("tnom").copied();
        audit_model_params(toks[1], &mtype, &pairs, &netlist.params, line_no, sink);
        netlist.mosfet_models.insert(mname, model);
    } else if mtype == "R" || mtype == "RES" {
        let g = |k: &str, d: f64| kv.get(k).copied().unwrap_or(d);
        audit_model_params(toks[1], "R", &pairs, &netlist.params, line_no, sink);
        netlist.resistor_models.insert(
            mname,
            ResistorModel {
                rsh: g("rsh", 0.0),
                narrow: g("narrow", 0.0),
                short: g("short", 0.0),
                defw: g("defw", 10e-6),
            },
        );
    } else if mtype == "C" {
        let g = |k: &str, d: f64| kv.get(k).copied().unwrap_or(d);
        audit_model_params(toks[1], "C", &pairs, &netlist.params, line_no, sink);
        netlist.capacitor_models.insert(
            mname,
            CapacitorModel {
                tc1: g("tc1", 0.0),
                tc2: g("tc2", 0.0),
                tnom: kv
                    .get("tnom")
                    .map(|&v| check_temperature(v, "capacitor tnom", line_no))
                    .transpose()?,
                cj: g("cj", 0.0),
                cjsw: g("cjsw", 0.0),
                narrow: g("narrow", 0.0),
                short: g("short", 0.0),
                defw: g("defw", 10e-6),
            },
        );
    } else if mtype == "NPN" || mtype == "PNP" {
        let mut model = BjtModelParams {
            name: toks[1].to_string(),
            bjt_type: if mtype == "PNP" {
                BjtType::Pnp
            } else {
                BjtType::Npn
            },
            ..Default::default()
        };
        if let Some(&v) = kv.get("is") {
            model.is = v;
        }
        if let Some(&v) = kv.get("bf") {
            model.bf = v;
        }
        if let Some(&v) = kv.get("br") {
            model.br = v;
        }
        if let Some(&v) = kv.get("nf") {
            model.nf = v;
        }
        if let Some(&v) = kv.get("nr") {
            model.nr = v;
        }
        model.vaf = kv
            .get("vaf")
            .or_else(|| kv.get("va"))
            .copied()
            .filter(|&v| v > 0.0);
        model.var = kv.get("var").copied().filter(|&v| v > 0.0);
        model.ikf = kv
            .get("ikf")
            .or_else(|| kv.get("ik"))
            .copied()
            .filter(|&v| v > 0.0);
        model.ikr = kv.get("ikr").copied().filter(|&v| v > 0.0);
        if let Some(&v) = kv.get("ise") {
            model.ise = v;
        }
        if let Some(&v) = kv.get("ne") {
            model.ne = v;
        }
        if let Some(&v) = kv.get("isc") {
            model.isc = v;
        }
        if let Some(&v) = kv.get("nc") {
            model.nc = v;
        }
        if let Some(&v) = kv.get("rb") {
            model.rb = v;
        }
        if let Some(&v) = kv.get("rc") {
            model.rc = v;
        }
        if let Some(&v) = kv.get("re") {
            model.re = v;
        }
        if let Some(&v) = kv.get("cje") {
            model.cje = v;
        }
        if let Some(&v) = kv.get("vje") {
            model.vje = v;
        }
        if let Some(&v) = kv.get("mje") {
            model.mje = v;
        }
        if let Some(&v) = kv.get("cjc") {
            model.cjc = v;
        }
        if let Some(&v) = kv.get("vjc") {
            model.vjc = v;
        }
        if let Some(&v) = kv.get("mjc") {
            model.mjc = v;
        }
        if let Some(&v) = kv.get("fc") {
            model.fc = v;
        }
        if let Some(&v) = kv.get("tf") {
            model.tf = v;
        }
        if let Some(&v) = kv.get("tr") {
            model.tr = v;
        }
        model.eg = kv.get("eg").copied();
        model.xti = kv.get("xti").copied();
        model.tnom = kv.get("tnom").copied();
        audit_model_params(toks[1], &mtype, &pairs, &netlist.params, line_no, sink);
        netlist.bjt_models.insert(mname, model);
    } else if mtype == "NJF" || mtype == "PJF" {
        let mut model = JfetModelParams {
            name: toks[1].to_string(),
            is_p: mtype == "PJF",
            ..Default::default()
        };
        if let Some(&v) = kv.get("vto").or_else(|| kv.get("vt0")) {
            model.vto = v;
        }
        if let Some(&v) = kv.get("beta") {
            model.beta = v;
        }
        if let Some(&v) = kv.get("lambda") {
            model.lambda = v;
        }
        if let Some(&v) = kv.get("rd") {
            model.rd = v;
        }
        if let Some(&v) = kv.get("rs") {
            model.rs = v;
        }
        if let Some(&v) = kv.get("is") {
            model.is = v;
        }
        if let Some(&v) = kv.get("cgs") {
            model.cgs = v;
        }
        if let Some(&v) = kv.get("cgd") {
            model.cgd = v;
        }
        if let Some(&v) = kv.get("pb") {
            model.pb = v;
        }
        if let Some(&v) = kv.get("fc") {
            model.fc = v;
        }
        model.tnom = kv.get("tnom").copied();
        audit_model_params(toks[1], &mtype, &pairs, &netlist.params, line_no, sink);
        netlist.jfet_models.insert(mname, model);
    } else if mtype == "NMF" || mtype == "PMF" {
        let mut model = MesfetModelParams {
            name: toks[1].to_string(),
            is_p: mtype == "PMF",
            ..Default::default()
        };
        if let Some(&v) = kv.get("vto").or_else(|| kv.get("vt0")) {
            model.vto = v;
        }
        if let Some(&v) = kv.get("beta") {
            model.beta = v;
        }
        if let Some(&v) = kv.get("b") {
            model.b = v;
        }
        if let Some(&v) = kv.get("alpha") {
            model.alpha = v;
        }
        if let Some(&v) = kv.get("lambda") {
            model.lambda = v;
        }
        if let Some(&v) = kv.get("rd") {
            model.rd = v;
        }
        if let Some(&v) = kv.get("rs") {
            model.rs = v;
        }
        if let Some(&v) = kv.get("is") {
            model.is = v;
        }
        if let Some(&v) = kv.get("cgs") {
            model.cgs = v;
        }
        if let Some(&v) = kv.get("cgd") {
            model.cgd = v;
        }
        if let Some(&v) = kv.get("pb") {
            model.pb = v;
        }
        if let Some(&v) = kv.get("fc") {
            model.fc = v;
        }
        model.tnom = kv.get("tnom").copied();
        audit_model_params(toks[1], &mtype, &pairs, &netlist.params, line_no, sink);
        netlist.mesfet_models.insert(mname, model);
    } else if mtype == "SW" || mtype == "CSW" {
        let is_current = mtype == "CSW";
        let mut model = SwitchModelParams {
            name: toks[1].to_string(),
            is_current,
            ..Default::default()
        };
        if is_current {
            if let Some(&v) = kv.get("it") {
                model.threshold = v;
            }
            if let Some(&v) = kv.get("ih") {
                model.hysteresis = v;
            }
        } else {
            if let Some(&v) = kv.get("vt") {
                model.threshold = v;
            }
            if let Some(&v) = kv.get("vh") {
                model.hysteresis = v;
            }
        }
        if let Some(&v) = kv.get("ron") {
            model.ron = v;
        }
        if let Some(&v) = kv.get("roff") {
            model.roff = v;
        }
        audit_model_params(toks[1], &mtype, &pairs, &netlist.params, line_no, sink);
        netlist.switch_models.insert(mname, model);
    } else if mtype == "LTRA" {
        let mut model = LtraModelParams {
            name: toks[1].to_string(),
            ..Default::default()
        };
        if let Some(&v) = kv.get("r") {
            model.r = v;
        }
        if let Some(&v) = kv.get("l") {
            model.l = v;
        }
        if let Some(&v) = kv.get("c") {
            model.c = v;
        }
        if let Some(&v) = kv.get("g") {
            model.g = v;
        }
        if let Some(&v) = kv.get("len") {
            model.len = v;
        }
        audit_model_params(toks[1], "LTRA", &pairs, &netlist.params, line_no, sink);
        netlist.ltra_models.insert(mname, model);
    } else if osdi_modules.contains(&mtype.to_ascii_lowercase()) {
        netlist.osdi_models.insert(
            mname,
            OsdiModelCard {
                name: toks[1].to_string(),
                module_name: toks[2].to_string(),
                params: kv,
            },
        );
    } else if ["L", "URC", "VDMOS", "TXL", "CPL"].contains(&mtype.as_str()) {
        sink.warn(
            line_no,
            code::IGNORED_DIRECTIVE,
            format!(
                "`.model {} {}`: model type `{}` is not supported; the card was ignored",
                toks[1], toks[2], toks[2]
            ),
        );
    } else {
        sink.fatal(
            line_no,
            format!(
                "`.model {} {}`: unknown model type `{}`",
                toks[1], toks[2], toks[2]
            ),
        );
    }
    Ok(())
}

/// Pseudo-code of a source-reader issue that refuses the deck (see [`DiagSink::fatal`]).
const REFUSE: &str = "refuse";

/// Waveform keywords an independent source may carry.
const SOURCE_FUNCS: [&str; 9] = [
    "pulse", "sin", "exp", "pwl", "sffm", "am", "trnoise", "trrandom", "external",
];

/// Parse the full impedance token. Ordinary SPICE numbers permit trailing
/// unit text, which would otherwise silently consume the imaginary part.
pub(crate) fn port_z0(raw: &str, params: &FxHashMap<String, f64>) -> Option<Complex64> {
    let part = |raw: &str| {
        if let Some(&v) = params.get(raw) {
            return Some(v);
        }
        let end = number_prefix_len(raw.as_bytes());
        if !matches!(
            &raw[end..],
            "" | "a" | "f" | "p" | "n" | "u" | "m" | "mil" | "k" | "meg" | "x" | "g" | "t"
        ) {
            return None;
        }
        parse_spice_number(raw, params)
    };
    let (r, x) = if let Some(pair) = raw.strip_prefix('(') {
        let (r, x) = pair.strip_suffix(')')?.split_once(',')?;
        (part(r.trim())?, part(x.trim())?)
    } else if let Some((i, sign)) = raw
        .char_indices()
        .skip(1)
        .find(|&(i, c)| matches!(c, '+' | '-') && raw.as_bytes()[i - 1] != b'e')
    {
        let x = &raw[i + 1..];
        let magnitude = x.strip_prefix('j').or_else(|| x.strip_suffix('j'))?;
        if magnitude.starts_with(['+', '-']) {
            return None;
        }
        (
            part(&raw[..i])?,
            part(magnitude)? * if sign == '-' { -1.0 } else { 1.0 },
        )
    } else {
        (part(raw)?, 0.0)
    };
    (r >= 0.0 && r.is_finite() && x.is_finite()).then(|| Complex64::new(r, x))
}

/// Splits a source specification into tokens: blanks, commas and parentheses separate (each parenthesis is a
/// token of its own) and `name = value` is glued back into `name=value`.
fn source_tokens(spec: &str) -> Vec<String> {
    let spaced = spec
        .replace('(', " ( ")
        .replace(')', " ) ")
        .replace(',', " , ")
        .replace('=', " = ");
    let raw: Vec<&str> = spaced.split_whitespace().collect();
    let mut out: Vec<String> = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == "," {
            i += 1;
            continue;
        }
        if raw[i] == "("
            && out
                .last()
                .is_some_and(|p| p.eq_ignore_ascii_case("z0=") || p.eq_ignore_ascii_case("z0"))
        {
            let end = raw[i..]
                .iter()
                .position(|&x| x == ")")
                .map_or(raw.len(), |offset| i + offset + 1);
            let pair = raw[i..end].join(" ");
            if let Some(field) = out.last_mut().filter(|p| p.ends_with('=')) {
                field.push_str(&pair);
            } else {
                out.push(pair);
            }
            i = end;
            continue;
        }
        if raw[i] == "=" {
            if let (Some(prev), Some(next)) = (out.last_mut(), raw.get(i + 1)) {
                prev.push('=');
                if *next == "(" && prev.eq_ignore_ascii_case("z0=") {
                    i += 1;
                    continue;
                }
                prev.push_str(next);
                i += 2;
                continue;
            }
        }
        out.push(raw[i].to_string());
        i += 1;
    }
    out
}

/// Reads the specification of an independent source (everything after its two nodes):
/// `[[DC] <value>] [AC <mag> [<phase>]] [DISTOF1/2 ...] [PULSE|SIN|EXP|PWL|SFFM (<args>) [r=<t>] [td=<t>]]`.
/// Parentheses are optional and an unclosed list runs to the end of the card (both as in ngspice). Returns the
/// waveform and the reader diagnostics (code, message).
#[allow(clippy::type_complexity)]
fn parse_source_spec(
    name: &str,
    spec: &str,
    params: &FxHashMap<String, f64>,
    line: usize,
    sink: &mut DiagSink,
) -> (
    SourceWaveform,
    f64,
    f64,
    Option<usize>,
    Complex64,
    Vec<(&'static str, String)>,
) {
    let toks = source_tokens(spec);
    let mut issues: Vec<(&'static str, String)> = Vec::new();
    let num = |t: &str| parse_spice_number(t, params);
    for t in &toks {
        if t.as_bytes()[0].is_ascii_digit() || t.starts_with(['.', '-', '+']) {
            audit_number(t, params, name, "value", line, sink);
        }
    }
    let mut explicit_dc: Option<f64> = None;
    let mut leading: Option<f64> = None;
    let mut ac_mag: f64 = 0.0;
    let mut ac_phase_deg: f64 = 0.0;
    let mut portnum: Option<usize> = None;
    let mut z0 = default_rf_z0();
    let mut has_z0 = false;
    let mut func: Option<(String, Vec<f64>)> = None;
    let mut repeat: Option<f64> = None;
    let mut delay: Option<f64> = None;
    let mut i = 0;
    // `r=` / `td=` options of PWL (inside or after the argument list)
    let mut option = |tok: &str, issues: &mut Vec<(&'static str, String)>| -> bool {
        let lower = tok.to_ascii_lowercase();
        let (slot, v) = if let Some(v) = lower.strip_prefix("r=") {
            (&mut repeat, v.to_string())
        } else if let Some(v) = lower.strip_prefix("td=") {
            (&mut delay, v.to_string())
        } else {
            return false;
        };
        match parse_spice_number(&v, params) {
            Some(x) => *slot = Some(x),
            None => issues.push((
                REFUSE,
                format!("{name}: `{tok}` is not a number and was ignored"),
            )),
        }
        true
    };
    while i < toks.len() {
        let tok = toks[i].as_str();
        let lower = tok.to_ascii_lowercase();
        if lower == "dc" {
            match toks.get(i + 1).and_then(|t| num(t)) {
                Some(v) => {
                    explicit_dc = Some(v);
                    i += 2;
                }
                None => {
                    issues.push((
                        REFUSE,
                        format!("{name}: `DC` is not followed by a number; the DC value defaults"),
                    ));
                    i += 1;
                }
            }
            continue;
        }
        if let Some(v) = lower.strip_prefix("dc=") {
            match num(v) {
                Some(x) => explicit_dc = Some(x),
                None => issues.push((
                    REFUSE,
                    format!("{name}: `{tok}` is not a number and was ignored"),
                )),
            }
            i += 1;
            continue;
        }
        if lower == "portnum" {
            if let Some(v) = toks.get(i + 1).and_then(|t| num(t)) {
                if v >= 1.0 && v.is_finite() {
                    portnum = Some(v.round() as usize);
                }
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if let Some(v) = lower.strip_prefix("portnum=") {
            if let Some(x) = num(v) {
                if x >= 1.0 && x.is_finite() {
                    portnum = Some(x.round() as usize);
                }
            }
            i += 1;
            continue;
        }
        if lower == "z0" || lower.starts_with("z0=") {
            let raw = if let Some(value) = lower.strip_prefix("z0=") {
                value.to_string()
            } else {
                i += 1;
                toks.get(i)
                    .map_or_else(String::new, |v| v.to_ascii_lowercase())
            };
            match port_z0(&raw, params) {
                Some(z) if !has_z0 && z.re>0.0 => z0 = z,
                _ => issues.push((
                    REFUSE,
                    format!(
                        "{name}: invalid or duplicate z0 '{raw}' (expected R, R±jX, R±Xj or (R,X), finite R > 0)"
                    ),
                )),
            }
            has_z0 = true;
            i += 1;
            continue;
        }
        if lower == "ac" {
            // Small-signal AC excitation: `AC [<mag> [<phase_deg>]]` (bare `AC` defaults to mag=1, phase=0)
            i += 1;
            if let Some(m) = toks.get(i).and_then(|t| num(t)) {
                ac_mag = m;
                i += 1;
                if let Some(ph) = toks.get(i).and_then(|t| num(t)) {
                    ac_phase_deg = ph;
                    i += 1;
                }
            } else {
                ac_mag = 1.0;
            }
            continue;
        }
        if let Some(v) = lower.strip_prefix("ac=") {
            if let Some(m) = num(v) {
                ac_mag = m;
            }
            i += 1;
            continue;
        }
        if lower == "distof1" || lower == "distof2" {
            i += 1;
            for _ in 0..2 {
                if toks.get(i).and_then(|t| num(t)).is_some() {
                    i += 1;
                }
            }
            continue;
        }
        if SOURCE_FUNCS.contains(&lower.as_str()) {
            i += 1;
            let mut args: Vec<f64> = Vec::new();
            if toks.get(i).map(String::as_str) == Some("(") {
                i += 1;
                let mut closed = false;
                while i < toks.len() {
                    let t = toks[i].as_str();
                    i += 1;
                    if t == ")" {
                        closed = true;
                        break;
                    }
                    if option(t, &mut issues) {
                        continue;
                    }
                    match num(t) {
                        Some(v) => args.push(v),
                        None => issues.push((
                            REFUSE,
                            format!(
                                "{name}: {} argument `{t}` is not a number and was dropped",
                                lower.to_ascii_uppercase()
                            ),
                        )),
                    }
                }
                if !closed {
                    issues.push((
                        code::MALFORMED_INPUT,
                        format!("{name}: the {} argument list is not closed by `)`; it was read to the end of the card", lower.to_ascii_uppercase()),
                    ));
                }
            } else {
                while let Some(v) = toks.get(i).and_then(|t| num(t)) {
                    args.push(v);
                    i += 1;
                }
            }
            while let Some(t) = toks.get(i) {
                if !option(t, &mut issues) {
                    break;
                }
                i += 1;
            }
            if func.is_some() {
                issues.push((
                    REFUSE,
                    format!(
                        "{name}: a second waveform `{}` was ignored",
                        lower.to_ascii_uppercase()
                    ),
                ));
            } else {
                func = Some((lower, args));
            }
            continue;
        }
        if !has_z0 && leading.is_none() && func.is_none() && explicit_dc.is_none() {
            if let Some(v) = num(tok) {
                leading = Some(v);
                i += 1;
                continue;
            }
        }
        issues.push((
            REFUSE,
            format!(
                "{name}: `{tok}` in the source specification was not understood and was ignored"
            ),
        ));
        i += 1;
    }

    let dc = explicit_dc.or(leading);
    let Some((fname, a)) = func else {
        return (
            SourceWaveform::Dc(dc.unwrap_or(0.0)),
            ac_mag,
            ac_phase_deg,
            portnum,
            z0,
            issues,
        );
    };
    let upper = fname.to_ascii_uppercase();
    let arg = |k: usize| a.get(k).copied();
    let need = |n: usize, issues: &mut Vec<(&'static str, String)>| {
        if a.len() < n {
            issues.push((
                REFUSE,
                format!(
                    "{name}: {upper} needs at least {n} arguments, {} given; the source is the constant {}",
                    a.len(),
                    dc.unwrap_or(0.0)
                ),
            ));
            false
        } else {
            true
        }
    };
    let extra = |n: usize, issues: &mut Vec<(&'static str, String)>| {
        if a.len() > n {
            issues.push((
                code::IGNORED_WAVEFORM,
                format!(
                    "{name}: {} {upper} argument(s) beyond the {n}th were ignored",
                    a.len() - n
                ),
            ));
        }
    };
    // a zero or negative rise / fall time or period means "use the default", as in SPICE
    let positive_or_default = |v: Option<f64>| v.filter(|x| *x > 0.0).unwrap_or(f64::NAN);
    let mut w = match fname.as_str() {
        "pulse" if need(2, &mut issues) => {
            extra(8, &mut issues);
            SourceWaveform::Pulse {
                dc_val: 0.0,
                v1: a[0],
                v2: a[1],
                td: arg(2).unwrap_or(0.0),
                tr: positive_or_default(arg(3)),
                tf: positive_or_default(arg(4)),
                pw: arg(5).unwrap_or(f64::NAN),
                per: positive_or_default(arg(6)),
            }
        }
        "sin" if need(2, &mut issues) => {
            extra(6, &mut issues);
            SourceWaveform::Sin {
                dc_val: 0.0,
                vo: a[0],
                va: a[1],
                freq: arg(2).unwrap_or(f64::NAN),
                td: arg(3).unwrap_or(0.0),
                theta: arg(4).unwrap_or(0.0),
                phase: arg(5).unwrap_or(0.0),
            }
        }
        "exp" if need(2, &mut issues) => {
            extra(6, &mut issues);
            SourceWaveform::Exp {
                dc_val: 0.0,
                v1: a[0],
                v2: a[1],
                td1: arg(2).unwrap_or(0.0),
                tau1: positive_or_default(arg(3)),
                td2: arg(4).unwrap_or(f64::NAN),
                tau2: positive_or_default(arg(5)),
            }
        }
        "sffm" if need(2, &mut issues) => {
            extra(7, &mut issues);
            SourceWaveform::Sffm {
                dc_val: 0.0,
                vo: a[0],
                va: a[1],
                fc: positive_or_default(arg(2)),
                mdi: arg(3).unwrap_or(0.0),
                fs: positive_or_default(arg(4)),
                phasec: arg(5).unwrap_or(0.0),
                phases: arg(6).unwrap_or(0.0),
            }
        }
        "pwl" if need(2, &mut issues) => {
            if a.len() % 2 == 1 {
                issues.push((
                    REFUSE,
                    format!("{name}: PWL has an odd number of values; the last one was ignored"),
                ));
            }
            let points: Vec<(f64, f64)> =
                a.as_chunks::<2>().0.iter().map(|&[t, v]| (t, v)).collect();
            if points.windows(2).any(|w| w[1].0 < w[0].0) {
                issues.push((
                    REFUSE,
                    format!(
                        "{name}: PWL time points are not in increasing order (SPICE rejects them)"
                    ),
                ));
            }
            SourceWaveform::Pwl {
                dc_val: 0.0,
                points,
                repeat,
                delay: delay.unwrap_or(0.0),
            }
        }
        "pulse" | "sin" | "exp" | "sffm" | "pwl" => SourceWaveform::Dc(dc.unwrap_or(0.0)),
        _ => {
            issues.push((
                REFUSE,
                format!(
                    "{name}: `{upper}(...)` waveforms are not supported; the source is the constant {} (SPICE evaluates the waveform)",
                    dc.unwrap_or(0.0)
                ),
            ));
            SourceWaveform::Dc(dc.unwrap_or(0.0))
        }
    };
    if (repeat.is_some() || delay.is_some()) && !matches!(w, SourceWaveform::Pwl { .. }) {
        issues.push((
            REFUSE,
            format!("{name}: `r=` / `td=` only apply to PWL and were ignored"),
        ));
    }
    // .op / .dc value: the DC attribute, else the value at t = 0 (SFFM: 0, as in ngspice)
    let at0 = if matches!(w, SourceWaveform::Sffm { .. }) {
        0.0
    } else {
        w.evaluate_at(0.0)
    };
    let dc_value = dc.unwrap_or(at0);
    match &mut w {
        SourceWaveform::Pulse { dc_val, .. }
        | SourceWaveform::Sin { dc_val, .. }
        | SourceWaveform::Exp { dc_val, .. }
        | SourceWaveform::Pwl { dc_val, .. }
        | SourceWaveform::Sffm { dc_val, .. } => *dc_val = dc_value,
        SourceWaveform::Dc(_) | SourceWaveform::Rf { .. } => {}
    }
    (w, ac_mag, ac_phase_deg, portnum, z0, issues)
}

/// Splits the fields of a `.ic` card into `(node, value)` pairs of `v(node)=value` assignments, accepting blanks
/// around `=` and inside the parentheses (`V( out ) = 5`). Fields that are not such an assignment are returned
/// separately (verbatim).
pub(crate) fn split_ic_assignments(fields: &[&str]) -> (Vec<(String, String)>, Vec<String>) {
    let mut joined = fields.join(" ");
    for (from, to) in [
        (" =", "="),
        ("= ", "="),
        ("( ", "("),
        (" (", "("),
        (" )", ")"),
    ] {
        while joined.contains(from) {
            joined = joined.replace(from, to);
        }
    }
    let mut pairs = Vec::new();
    let mut rejected = Vec::new();
    for tok in joined.split_whitespace() {
        let parsed = tok
            .get(..2)
            .filter(|p| p.eq_ignore_ascii_case("v("))
            .and_then(|_| tok[2..].split_once(")="))
            .filter(|(node, val)| !node.is_empty() && !val.is_empty() && !node.contains(','));
        match parsed {
            Some((node, val)) => pairs.push((node.to_string(), val.to_string())),
            None => rejected.push(tok.to_string()),
        }
    }
    (pairs, rejected)
}

fn parse_statement(
    line_no: usize,
    line: &str,
    netlist: &mut Netlist,
    sink: &mut DiagSink,
    state: &mut ParseState,
) -> SimResult<()> {
    let toks: Vec<&str> = line.split_whitespace().collect();
    if toks.is_empty() {
        return Ok(());
    }
    let first = toks[0];
    if let Some(cmd) = first.strip_prefix('.') {
        let cmd_lower = cmd.to_ascii_lowercase();
        match cmd_lower.as_str() {
            "hb" | "pss" | "step" | "loadpull" | "sourcepull" | "four" | "meas" | "measure" => {
                netlist
                    .rf
                    .parse(line)
                    .map_err(|message| SimError::ParseError {
                        line: line_no,
                        message,
                    })?
            }
            "op" => {
                netlist.analyses.push(AnalysisCmd::Op);
            }
            "dc" => {
                if toks.len() != 5 && toks.len() != 9 {
                    return Err(SimError::ParseError {
                        line: line_no,
                        message: format!(
                            ".dc takes <var> <start> <stop> <step> [<var2> <start2> <stop2> <step2>], {} field(s) given",
                            toks.len() - 1
                        ),
                    });
                }
                let mut sweeps = Vec::with_capacity(2);
                for chunk in toks[1..].chunks(4) {
                    let mut vals = [0.0; 3];
                    for (k, field) in ["start", "stop", "step"].iter().enumerate() {
                        let raw = chunk[k + 1];
                        vals[k] = parse_spice_number(raw, &netlist.params).ok_or_else(|| {
                            SimError::ParseError {
                                line: line_no,
                                message: format!("Invalid .dc {field} value `{raw}`"),
                            }
                        })?;
                        audit_number(raw, &netlist.params, ".dc", field, line_no, sink);
                    }
                    sweeps.push(DcSweep {
                        name: chunk[0].to_string(),
                        start: vals[0],
                        stop: vals[1],
                        step: vals[2],
                    });
                }
                let outer = sweeps.get(1).cloned();
                let inner = sweeps.swap_remove(0);
                netlist.analyses.push(AnalysisCmd::Dc {
                    source_name: inner.name,
                    start: inner.start,
                    stop: inner.stop,
                    step: inner.step,
                    outer,
                });
            }
            "tran" => {
                if toks.len() < 3 {
                    return Err(SimError::ParseError {
                        line: line_no,
                        message: ".tran requires <tstep> <tstop>".to_string(),
                    });
                }
                let tstep = parse_spice_number(toks[1], &netlist.params).ok_or_else(|| {
                    SimError::ParseError {
                        line: line_no,
                        message: "Invalid .tran tstep".to_string(),
                    }
                })?;
                let tstop = parse_spice_number(toks[2], &netlist.params).ok_or_else(|| {
                    SimError::ParseError {
                        line: line_no,
                        message: "Invalid .tran tstop".to_string(),
                    }
                })?;
                // optional positional fields after tstop; `uic` may appear anywhere after them
                let optional: Vec<&str> = toks[3..]
                    .iter()
                    .copied()
                    .filter(|t| !t.eq_ignore_ascii_case("uic"))
                    .collect();
                let tstart = optional
                    .first()
                    .and_then(|s| parse_spice_number(s, &netlist.params))
                    .unwrap_or(0.0);
                let tmax = optional
                    .get(1)
                    .and_then(|s| parse_spice_number(s, &netlist.params));
                audit_number(toks[1], &netlist.params, ".tran", "tstep", line_no, sink);
                audit_number(toks[2], &netlist.params, ".tran", "tstop", line_no, sink);
                let uic = audit_tran(&toks, tstop, &netlist.params, line_no, sink);
                if uic {
                    state.uic_line.get_or_insert(line_no);
                }
                netlist.analyses.push(AnalysisCmd::Tran {
                    tstep,
                    tstop,
                    tstart,
                    tmax,
                    uic,
                });
            }
            "ac" => {
                // `.ac <dec|oct|lin> <npts> <fstart> <fstop>`
                if toks.len() < 5 {
                    return Err(SimError::ParseError {
                        line: line_no,
                        message: ".ac requires `<dec|oct|lin> <points> <fstart> <fstop>`"
                            .to_string(),
                    });
                }
                let sweep = match toks[1].to_ascii_lowercase().as_str() {
                    "dec" => AcSweepType::Dec,
                    "oct" => AcSweepType::Oct,
                    "lin" => AcSweepType::Lin,
                    other => {
                        return Err(SimError::ParseError {
                            line: line_no,
                            message: format!(
                                ".ac: unknown sweep type `{other}` (expected dec, oct, or lin)"
                            ),
                        });
                    }
                };
                let pts_f = parse_spice_number(toks[2], &netlist.params).ok_or_else(|| {
                    SimError::ParseError {
                        line: line_no,
                        message: format!(".ac: invalid point count `{}`", toks[2]),
                    }
                })?;
                let fstart = parse_spice_number(toks[3], &netlist.params).ok_or_else(|| {
                    SimError::ParseError {
                        line: line_no,
                        message: format!(".ac: invalid fstart `{}`", toks[3]),
                    }
                })?;
                let fstop = parse_spice_number(toks[4], &netlist.params).ok_or_else(|| {
                    SimError::ParseError {
                        line: line_no,
                        message: format!(".ac: invalid fstop `{}`", toks[4]),
                    }
                })?;
                if pts_f < 1.0 || !pts_f.is_finite() {
                    return Err(SimError::ParseError {
                        line: line_no,
                        message: format!(".ac: point count `{pts_f}` must be >= 1"),
                    });
                }
                netlist.analyses.push(AnalysisCmd::Ac {
                    sweep,
                    points: pts_f.round() as usize,
                    fstart,
                    fstop,
                });
            }
            "sp" => {
                // `.sp <dec|oct|lin> <npts> <fstart> <fstop> [<donoise>]`
                if toks.len() < 5 {
                    return Err(SimError::ParseError {
                        line: line_no,
                        message:
                            ".sp requires `<dec|oct|lin> <points> <fstart> <fstop> [<donoise>]`"
                                .to_string(),
                    });
                }
                let sweep = match toks[1].to_ascii_lowercase().as_str() {
                    "dec" => AcSweepType::Dec,
                    "oct" => AcSweepType::Oct,
                    "lin" => AcSweepType::Lin,
                    other => {
                        return Err(SimError::ParseError {
                            line: line_no,
                            message: format!(
                                ".sp: unknown sweep type `{other}` (expected dec, oct, or lin)"
                            ),
                        });
                    }
                };
                let pts_f = parse_spice_number(toks[2], &netlist.params).ok_or_else(|| {
                    SimError::ParseError {
                        line: line_no,
                        message: format!(".sp: invalid point count `{}`", toks[2]),
                    }
                })?;
                let fstart = parse_spice_number(toks[3], &netlist.params).ok_or_else(|| {
                    SimError::ParseError {
                        line: line_no,
                        message: format!(".sp: invalid fstart `{}`", toks[3]),
                    }
                })?;
                let fstop = parse_spice_number(toks[4], &netlist.params).ok_or_else(|| {
                    SimError::ParseError {
                        line: line_no,
                        message: format!(".sp: invalid fstop `{}`", toks[4]),
                    }
                })?;
                if pts_f < 1.0 || !pts_f.is_finite() {
                    return Err(SimError::ParseError {
                        line: line_no,
                        message: format!(".sp: point count `{pts_f}` must be >= 1"),
                    });
                }
                let donoise = toks
                    .get(5)
                    .and_then(|t| parse_spice_number(t, &netlist.params))
                    .is_some_and(|v| v != 0.0);
                netlist.analyses.push(AnalysisCmd::Sp {
                    sweep,
                    points: pts_f.round() as usize,
                    fstart,
                    fstop,
                    donoise,
                });
            }
            "noise" => {
                // `.noise v(<out>[,<ref>]) <input_src> <dec|oct|lin> <points> <fstart> <fstop> [<pts_per_summary>]`
                if toks.len() < 7 {
                    return Err(SimError::ParseError {
                        line: line_no,
                        message: ".noise requires `v(<out>[,<ref>]) <src> <dec|oct|lin> <points> <fstart> <fstop>`".to_string(),
                    });
                }
                // Reconstruct `v(a, b)` even if split across spaces/commas
                let mut rest_idx = 1usize;
                let mut out_spec = toks[rest_idx].to_string();
                rest_idx += 1;
                while out_spec.contains('(') && !out_spec.contains(')') && rest_idx < toks.len() {
                    out_spec.push_str(toks[rest_idx]);
                    rest_idx += 1;
                }
                if toks.len() < rest_idx + 5 {
                    return Err(SimError::ParseError {
                        line: line_no,
                        message: ".noise requires `<src> <dec|oct|lin> <points> <fstart> <fstop>` after output specification".to_string(),
                    });
                }
                let out_lower = out_spec.to_ascii_lowercase();
                let inner = out_lower
                    .strip_prefix("v(")
                    .and_then(|s| s.strip_suffix(')'))
                    .ok_or_else(|| SimError::ParseError {
                        line: line_no,
                        message: format!(
                            ".noise: output `{out_spec}` must be `v(<node>)` or `v(<n+>,<n->)`"
                        ),
                    })?;
                let mut parts = inner.split(',').map(str::trim).filter(|s| !s.is_empty());
                let pos_name = parts.next().ok_or_else(|| SimError::ParseError {
                    line: line_no,
                    message: format!(".noise: missing output node in `{out_spec}`"),
                })?;
                let neg_name = parts.next().unwrap_or("0");
                let out_pos = netlist.intern_node(pos_name);
                let out_neg = netlist.intern_node(neg_name);
                let input_src = toks[rest_idx].to_string();
                let sweep = match toks[rest_idx + 1].to_ascii_lowercase().as_str() {
                    "dec" => AcSweepType::Dec,
                    "oct" => AcSweepType::Oct,
                    "lin" => AcSweepType::Lin,
                    other => {
                        return Err(SimError::ParseError {
                            line: line_no,
                            message: format!(
                                ".noise: unknown sweep type `{other}` (expected dec, oct, or lin)"
                            ),
                        });
                    }
                };
                let pts_f =
                    parse_spice_number(toks[rest_idx + 2], &netlist.params).ok_or_else(|| {
                        SimError::ParseError {
                            line: line_no,
                            message: format!(
                                ".noise: invalid point count `{}`",
                                toks[rest_idx + 2]
                            ),
                        }
                    })?;
                let fstart =
                    parse_spice_number(toks[rest_idx + 3], &netlist.params).ok_or_else(|| {
                        SimError::ParseError {
                            line: line_no,
                            message: format!(".noise: invalid fstart `{}`", toks[rest_idx + 3]),
                        }
                    })?;
                let fstop =
                    parse_spice_number(toks[rest_idx + 4], &netlist.params).ok_or_else(|| {
                        SimError::ParseError {
                            line: line_no,
                            message: format!(".noise: invalid fstop `{}`", toks[rest_idx + 4]),
                        }
                    })?;
                if pts_f < 1.0 || !pts_f.is_finite() {
                    return Err(SimError::ParseError {
                        line: line_no,
                        message: format!(".noise: point count `{pts_f}` must be >= 1"),
                    });
                }
                netlist.analyses.push(AnalysisCmd::Noise {
                    out_pos,
                    out_neg,
                    input_src,
                    sweep,
                    points: pts_f.round() as usize,
                    fstart,
                    fstop,
                });
            }
            "temp" => {
                let vals: Vec<Option<f64>> = toks[1..]
                    .iter()
                    .map(|t| parse_spice_number(t, &netlist.params))
                    .collect();
                match vals.as_slice() {
                    [Some(t)] => netlist.temp = Some(check_temperature(*t, "`.temp`", line_no)?),
                    [] | [None] => sink.warn(
                        line_no,
                        code::MALFORMED_INPUT,
                        format!("`{}` has no numeric temperature and was ignored", clip(line)),
                    ),
                    _ => sink.warn(
                        line_no,
                        code::IGNORED_TEMPERATURE,
                        format!(
                            "`{}`: temperature lists are not supported (one temperature per run); the circuit stays at {} °C",
                            clip(line),
                            netlist.temp.unwrap_or(crate::temperature::DEFAULT_TEMP_C)
                        ),
                    ),
                }
            }
            "options" | "option" | "opt" => {
                for param in scan_key_values(&toks[1..].join(" "), &netlist.params) {
                    match (param.key.as_str(), param.val) {
                        ("method", _) if param.raw.eq_ignore_ascii_case("gear") => {
                            netlist.transient_gear = true;
                        }
                        ("method", _) if param.raw.eq_ignore_ascii_case("trap") => {
                            netlist.transient_gear = false;
                        }
                        ("temp", Some(v)) => {
                            netlist.temp = Some(check_temperature(v, "`.options temp`", line_no)?)
                        }
                        ("tnom", Some(v)) => {
                            netlist.tnom = Some(check_temperature(v, "`.options tnom`", line_no)?)
                        }
                        ("gmin", Some(v)) if v >= 0.0 && v.is_finite() => netlist.gmin = Some(v),
                        ("gmin", Some(v)) => sink.fatal(
                            line_no,
                            format!("`.options gmin={v}` is not a valid conductance"),
                        ),
                        _ => {}
                    }
                }
                audit_ignored_dot_card(&cmd_lower, &toks, &netlist.params, line_no, sink);
            }
            "nodeset" => {
                let (pairs, rejected) = split_ic_assignments(&toks[1..]);
                audit_ic(&pairs, &rejected, &netlist.params, line_no, sink);
                for (node, val) in &pairs {
                    if let Some(v) = parse_spice_number(val, &netlist.params) {
                        let node_id = netlist.intern_node(node);
                        netlist.nodesets.insert(node_id, v);
                    }
                }
            }
            "ic" => {
                let (pairs, rejected) = split_ic_assignments(&toks[1..]);
                audit_ic(&pairs, &rejected, &netlist.params, line_no, sink);
                for (node, val) in &pairs {
                    if let Some(v) = parse_spice_number(val, &netlist.params) {
                        let node_id = netlist.intern_node(node);
                        netlist.initial_conditions.insert(node_id, v);
                    }
                }
            }
            _ => {
                // Everything else (`.end`, `.options`, `.print`, `.save`, `.plot`, `.temp`, ...) is not
                // interpreted; each ignored card is reported (never silently dropped).
                audit_ignored_dot_card(&cmd_lower, &toks, &netlist.params, line_no, sink);
            }
        }
        return Ok(());
    }

    if !state.seen_names.insert(name_hash(first)) {
        sink.fatal(
            line_no,
            format!("element name `{first}` is used more than once (SPICE rejects the netlist)"),
        );
    }

    let lead = first.as_bytes()[0].to_ascii_uppercase();
    match lead {
        b'R' => {
            if toks.len() < 4 {
                return Err(SimError::ParseError {
                    line: line_no,
                    message: "Resistor requires `R<name> <n+> <n-> <value>`".to_string(),
                });
            }
            let n_pos = netlist.intern_node(toks[1]);
            let n_neg = netlist.intern_node(toks[2]);
            let (val_str, tail_start) = if toks[3].eq_ignore_ascii_case("r")
                && toks.get(4) == Some(&"=")
                && toks.len() >= 6
            {
                (toks[5], 6usize)
            } else if let Some(rest) = toks[3]
                .strip_prefix("r=")
                .or_else(|| toks[3].strip_prefix("R="))
            {
                if rest.is_empty() && toks.len() >= 5 {
                    (toks[4], 5usize)
                } else {
                    (rest, 4usize)
                }
            } else {
                (toks[3], 4usize)
            };
            let model = netlist
                .resistor_models
                .get(&toks[3].to_ascii_lowercase())
                .cloned();
            let resistance = if let Some(rm) = model {
                let kv = extract_key_values(&toks[4..].join(" "), &netlist.params);
                semiconductor_resistance(first, &rm, &kv, line_no)?
            } else {
                let r = parse_spice_number(val_str, &netlist.params).ok_or_else(|| {
                    SimError::ParseError {
                        line: line_no,
                        message: format!("Invalid resistance value `{val_str}`"),
                    }
                })?;
                audit_number(val_str, &netlist.params, first, "value", line_no, sink);
                r
            };
            audit_nodes(first, &toks[1..3], line_no, sink);
            if resistance == 0.0 {
                sink.warn(
                    line_no,
                    code::MALFORMED_INPUT,
                    format!("{first}: resistance {val_str} is zero; RustSpice substitutes 1e-6 ohm (SPICE rejects R=0)"),
                );
            }
            audit_element_tail(
                Elem::R,
                first,
                &toks[tail_start..],
                &netlist.params,
                line_no,
                sink,
            );
            let kv = extract_key_values(&toks[tail_start..].join(" "), &netlist.params);
            // m parallel copies
            let resistance = resistance / instance_multiplier(&kv, first, line_no, sink);
            PendingTc::record(
                state,
                LinearKind::R,
                netlist.resistors.len(),
                &kv,
                None,
                line_no,
            );
            if let Some(&m) = kv.get("m").filter(|&&m| m > 0.) {
                netlist.folded_m.insert(first.to_string(), m);
            }
            netlist.resistors.push(ResistorInstance {
                name: first.to_string(),
                n_pos,
                n_neg,
                resistance,
            });
        }
        b'C' => {
            if toks.len() < 4 {
                return Err(SimError::ParseError {
                    line: line_no,
                    message: "Capacitor requires `C<name> <n+> <n-> <value>`".to_string(),
                });
            }
            let n_pos = netlist.intern_node(toks[1]);
            let n_neg = netlist.intern_node(toks[2]);
            let (val_str, tail_start) = if toks[3].eq_ignore_ascii_case("c")
                && toks.get(4) == Some(&"=")
                && toks.len() >= 6
            {
                (toks[5], 6usize)
            } else if let Some(rest) = toks[3]
                .strip_prefix("c=")
                .or_else(|| toks[3].strip_prefix("C="))
            {
                if rest.is_empty() && toks.len() >= 5 {
                    (toks[4], 5usize)
                } else {
                    (rest, 4usize)
                }
            } else {
                (toks[3], 4usize)
            };
            let model = netlist
                .capacitor_models
                .get(&toks[3].to_ascii_lowercase())
                .cloned();
            let capacitance = if let Some(cm) = &model {
                let kv = extract_key_values(&toks[4..].join(" "), &netlist.params);
                semiconductor_capacitance(first, cm, &kv, line_no)?
            } else {
                let c = parse_spice_number(val_str, &netlist.params).ok_or_else(|| {
                    SimError::ParseError {
                        line: line_no,
                        message: format!("Invalid capacitance value `{val_str}`"),
                    }
                })?;
                audit_number(val_str, &netlist.params, first, "value", line_no, sink);
                c
            };
            audit_nodes(first, &toks[1..3], line_no, sink);
            audit_element_tail(
                Elem::C,
                first,
                &toks[tail_start..],
                &netlist.params,
                line_no,
                sink,
            );
            let kv = extract_key_values(line, &netlist.params);
            let capacitance = capacitance
                * kv.get("scale").copied().unwrap_or(1.0)
                * instance_multiplier(&kv, first, line_no, sink);
            PendingTc::record(
                state,
                LinearKind::C,
                netlist.capacitors.len(),
                &kv,
                model.as_ref(),
                line_no,
            );
            if let Some(ic) = kv.get("ic") {
                state
                    .pending_elem_ic
                    .push((line_no, format!("{first}: ic={ic}")));
            }
            if let Some(&m) = kv.get("m").filter(|&&m| m > 0.) {
                netlist.folded_m.insert(first.to_string(), m);
            }
            if let Some(&scale) = kv.get("scale") {
                netlist.capacitor_scale.insert(first.to_string(), scale);
            }
            netlist.capacitors.push(CapacitorInstance {
                name: first.to_string(),
                n_pos,
                n_neg,
                capacitance,
                ic: kv.get("ic").copied(),
            });
        }
        b'L' => {
            if toks.len() < 4 {
                return Err(SimError::ParseError {
                    line: line_no,
                    message: "Inductor requires `L<name> <n+> <n-> <value>`".to_string(),
                });
            }
            let n_pos = netlist.intern_node(toks[1]);
            let n_neg = netlist.intern_node(toks[2]);
            let (val_str, tail_start) = if toks[3].eq_ignore_ascii_case("l")
                && toks.get(4) == Some(&"=")
                && toks.len() >= 6
            {
                (toks[5], 6usize)
            } else if let Some(rest) = toks[3]
                .strip_prefix("l=")
                .or_else(|| toks[3].strip_prefix("L="))
            {
                if rest.is_empty() && toks.len() >= 5 {
                    (toks[4], 5usize)
                } else {
                    (rest, 4usize)
                }
            } else {
                (toks[3], 4usize)
            };
            let inductance = parse_spice_number(val_str, &netlist.params).ok_or_else(|| {
                SimError::ParseError {
                    line: line_no,
                    message: format!("Invalid inductance value `{val_str}`"),
                }
            })?;
            audit_nodes(first, &toks[1..3], line_no, sink);
            audit_number(val_str, &netlist.params, first, "value", line_no, sink);
            audit_element_tail(
                Elem::L,
                first,
                &toks[tail_start..],
                &netlist.params,
                line_no,
                sink,
            );
            let kv = extract_key_values(line, &netlist.params);
            // m parallel inductors
            let inductance = inductance / instance_multiplier(&kv, first, line_no, sink);
            PendingTc::record(
                state,
                LinearKind::L,
                netlist.inductors.len(),
                &kv,
                None,
                line_no,
            );
            if let Some(ic) = kv.get("ic") {
                state
                    .pending_elem_ic
                    .push((line_no, format!("{first}: ic={ic}")));
            }
            if let Some(&m) = kv.get("m").filter(|&&m| m > 0.) {
                netlist.folded_m.insert(first.to_string(), m);
            }
            netlist.inductors.push(InductorInstance {
                name: first.to_string(),
                n_pos,
                n_neg,
                inductance,
                ic: kv.get("ic").copied(),
            });
        }
        b'G' | b'E' if poly_dimension(&toks).is_some() => {
            let (dim, at) = poly_dimension(&toks).unwrap_or((0, 0));
            if dim != 1 {
                return Err(SimError::ParseError {
                    line: line_no,
                    message: format!("{first}: POLY({dim}) is not supported (only POLY(1) is)"),
                });
            }
            if toks.len() < at + 3 {
                return Err(SimError::ParseError {
                    line: line_no,
                    message: format!(
                        "{first}: POLY(1) needs <nc+> <nc-> and at least one coefficient"
                    ),
                });
            }
            let n_pos = netlist.intern_node(toks[1]);
            let n_neg = netlist.intern_node(toks[2]);
            let nc_pos = netlist.intern_node(toks[at]);
            let nc_neg = netlist.intern_node(toks[at + 1]);
            audit_nodes(
                first,
                &[toks[1], toks[2], toks[at], toks[at + 1]],
                line_no,
                sink,
            );
            let mut coeffs = Vec::with_capacity(toks.len() - at - 2);
            for raw in &toks[at + 2..] {
                let c = parse_spice_number(raw, &netlist.params).ok_or_else(|| {
                    SimError::ParseError {
                        line: line_no,
                        message: format!("{first}: POLY coefficient `{raw}` is not a number"),
                    }
                })?;
                audit_number(raw, &netlist.params, first, "coefficient", line_no, sink);
                coeffs.push(c);
            }
            // SPICE: a one-dimensional polynomial with a single coefficient is the linear term
            if coeffs.len() == 1 {
                coeffs.insert(0, 0.0);
            }
            let name = first.to_string();
            if lead == b'E' {
                netlist.vcvs.push(VcvsInstance {
                    name,
                    n_pos,
                    n_neg,
                    nc_pos,
                    nc_neg,
                    coeffs,
                });
            } else {
                netlist.poly_vccs.push(PolyVccsInstance {
                    name,
                    n_pos,
                    n_neg,
                    nc_pos,
                    nc_neg,
                    coeffs,
                });
            }
        }
        b'E' => {
            if toks.len() < 6 {
                return Err(SimError::ParseError {
                    line: line_no,
                    message: "VCVS requires `E<name> <n+> <n-> <nc+> <nc-> <gain>`".to_string(),
                });
            }
            let n_pos = netlist.intern_node(toks[1]);
            let n_neg = netlist.intern_node(toks[2]);
            let nc_pos = netlist.intern_node(toks[3]);
            let nc_neg = netlist.intern_node(toks[4]);
            let gain = parse_spice_number(toks[5], &netlist.params).ok_or_else(|| {
                SimError::ParseError {
                    line: line_no,
                    message: format!("{first}: invalid VCVS gain `{}`", toks[5]),
                }
            })?;
            audit_nodes(first, &toks[1..5], line_no, sink);
            audit_number(toks[5], &netlist.params, first, "gain", line_no, sink);
            audit_element_tail(
                Elem::Controlled,
                first,
                &toks[6..],
                &netlist.params,
                line_no,
                sink,
            );
            netlist.vcvs.push(VcvsInstance {
                name: first.to_string(),
                n_pos,
                n_neg,
                nc_pos,
                nc_neg,
                coeffs: vec![0.0, gain],
            });
        }
        b'F' | b'H' => {
            let what = if lead == b'F' { "CCCS" } else { "CCVS" };
            if toks.len() < 5 {
                return Err(SimError::ParseError {
                    line: line_no,
                    message: format!(
                        "{what} requires `{}<name> <n+> <n-> <vsource> <value>`",
                        lead as char
                    ),
                });
            }
            if toks[3].to_ascii_lowercase().starts_with("poly") {
                return Err(SimError::ParseError {
                    line: line_no,
                    message: format!("{first}: POLY current-controlled sources are not supported"),
                });
            }
            let n_pos = netlist.intern_node(toks[1]);
            let n_neg = netlist.intern_node(toks[2]);
            let value = parse_spice_number(toks[4], &netlist.params).ok_or_else(|| {
                SimError::ParseError {
                    line: line_no,
                    message: format!("{first}: invalid {what} value `{}`", toks[4]),
                }
            })?;
            audit_nodes(first, &toks[1..3], line_no, sink);
            audit_number(toks[4], &netlist.params, first, "value", line_no, sink);
            audit_element_tail(
                Elem::Controlled,
                first,
                &toks[5..],
                &netlist.params,
                line_no,
                sink,
            );
            state
                .controls
                .push((line_no, first.to_string(), toks[3].to_string(), b'V'));
            let (name, control) = (first.to_string(), toks[3].to_string());
            if lead == b'F' {
                netlist.cccs.push(CccsInstance {
                    name,
                    n_pos,
                    n_neg,
                    control,
                    gain: value,
                });
            } else {
                netlist.ccvs.push(CcvsInstance {
                    name,
                    n_pos,
                    n_neg,
                    control,
                    r: value,
                });
            }
        }
        b'K' => {
            if toks.len() < 4 {
                return Err(SimError::ParseError {
                    line: line_no,
                    message: "Coupling requires `K<name> <L1> <L2> <k>`".to_string(),
                });
            }
            let k = parse_spice_number(toks[3], &netlist.params).ok_or_else(|| {
                SimError::ParseError {
                    line: line_no,
                    message: format!("{first}: invalid coupling coefficient `{}`", toks[3]),
                }
            })?;
            if !(k.abs() > 0.0 && k.abs() <= 1.0) {
                return Err(SimError::ParseError {
                    line: line_no,
                    message: format!("{first}: coupling coefficient {k} is not in (0, 1]"),
                });
            }
            audit_number(toks[3], &netlist.params, first, "k", line_no, sink);
            audit_element_tail(
                Elem::Controlled,
                first,
                &toks[4..],
                &netlist.params,
                line_no,
                sink,
            );
            state
                .controls
                .push((line_no, first.to_string(), toks[1].to_string(), b'L'));
            state
                .controls
                .push((line_no, first.to_string(), toks[2].to_string(), b'L'));
            netlist.mutuals.push(MutualInstance {
                name: first.to_string(),
                l1: toks[1].to_string(),
                l2: toks[2].to_string(),
                k,
            });
        }
        b'G' => {
            if toks.len() < 6 {
                return Err(SimError::ParseError {
                    line: line_no,
                    message: "VCCS requires `G<name> <n+> <n-> <nc+> <nc-> <gm>`".to_string(),
                });
            }
            let n_pos = netlist.intern_node(toks[1]);
            let n_neg = netlist.intern_node(toks[2]);
            let nc_pos = netlist.intern_node(toks[3]);
            let nc_neg = netlist.intern_node(toks[4]);
            let gm = parse_spice_number(toks[5], &netlist.params).ok_or_else(|| {
                SimError::ParseError {
                    line: line_no,
                    message: format!("Invalid VCCS transconductance `{}`", toks[5]),
                }
            })?;
            audit_nodes(first, &toks[1..5], line_no, sink);
            audit_number(toks[5], &netlist.params, first, "gm", line_no, sink);
            audit_element_tail(Elem::G, first, &toks[6..], &netlist.params, line_no, sink);
            let kv = extract_key_values(&toks[6..].join(" "), &netlist.params);
            let gm = gm * instance_multiplier(&kv, first, line_no, sink);
            netlist.vccs.push(VccsInstance {
                name: first.to_string(),
                n_pos,
                n_neg,
                nc_pos,
                nc_neg,
                gm,
            });
        }
        b'V' => {
            if toks.len() < 3 {
                return Err(SimError::ParseError {
                    line: line_no,
                    message: "Voltage source requires `V<name> <n+> <n-> <spec>`".to_string(),
                });
            }
            let n_pos = netlist.intern_node(toks[1]);
            let n_neg = netlist.intern_node(toks[2]);
            let (waveform, ac_mag, ac_phase_deg, portnum, z0, issues) =
                parse_source_spec(first, &toks[3..].join(" "), &netlist.params, line_no, sink);
            audit_nodes(first, &toks[1..3], line_no, sink);
            for (c, msg) in issues {
                if c == REFUSE {
                    sink.fatal(line_no, msg);
                } else {
                    sink.warn(line_no, c, msg);
                }
            }
            netlist.v_sources.push(VoltageSourceInstance {
                name: first.to_string(),
                n_pos,
                n_neg,
                waveform,
                ac_mag,
                ac_phase_deg,
                portnum,
                z0,
            });
        }
        b'P' => {
            // Standalone RF Port card: `P<name> <n+> <n-> [portnum=<k>] [z0=<50>] [dc=<0>]`
            if toks.len() < 3 {
                return Err(SimError::ParseError {
                    line: line_no,
                    message: "RF Port requires `P<name> <n+> <n-> [portnum=<k>] [z0=<50>]`"
                        .to_string(),
                });
            }
            let n_pos = netlist.intern_node(toks[1]);
            let n_neg = netlist.intern_node(toks[2]);
            let (ordinary, extra) =
                crate::rf::port_fields(&toks[3..]).map_err(|message| SimError::ParseError {
                    line: line_no,
                    message,
                })?;
            let (mut waveform, mut ac_mag, mut ac_phase_deg, parsed_portnum, z0, issues) =
                parse_source_spec(first, &ordinary, &netlist.params, line_no, sink);
            if !extra.is_empty() {
                let (port, tones) =
                    crate::rf::Port::parse(extra, z0, &netlist.params, state.deck_dir.as_deref())
                        .map_err(|message| SimError::ParseError {
                        line: line_no,
                        message,
                    })?;
                if let Some(tone) = tones.first() {
                    ac_mag = tone.peak;
                    ac_phase_deg = tone.phase;
                    waveform = SourceWaveform::Rf {
                        dc: waveform.dc_value(),
                        tones,
                    };
                }
                netlist.rf.ports.insert(first.into(), port);
            }
            audit_nodes(first, &toks[1..3], line_no, sink);
            for (c, msg) in issues {
                if c == REFUSE {
                    sink.fatal(line_no, msg);
                } else {
                    sink.warn(line_no, c, msg);
                }
            }
            let default_pnum = netlist
                .v_sources
                .iter()
                .filter_map(|v| v.portnum)
                .max()
                .unwrap_or(0)
                + 1;
            netlist.v_sources.push(VoltageSourceInstance {
                name: first.to_string(),
                n_pos,
                n_neg,
                waveform,
                ac_mag,
                ac_phase_deg,
                portnum: Some(parsed_portnum.unwrap_or(default_pnum)),
                z0,
            });
        }
        b'I' => {
            if toks.len() < 3 {
                return Err(SimError::ParseError {
                    line: line_no,
                    message: "Current source requires `I<name> <n+> <n-> <spec>`".to_string(),
                });
            }
            let n_pos = netlist.intern_node(toks[1]);
            let n_neg = netlist.intern_node(toks[2]);
            let (waveform, ac_mag, ac_phase_deg, _, _, issues) =
                parse_source_spec(first, &toks[3..].join(" "), &netlist.params, line_no, sink);
            audit_nodes(first, &toks[1..3], line_no, sink);
            for (c, msg) in issues {
                if c == REFUSE {
                    sink.fatal(line_no, msg);
                } else {
                    sink.warn(line_no, c, msg);
                }
            }
            netlist.i_sources.push(CurrentSourceInstance {
                name: first.to_string(),
                n_pos,
                n_neg,
                waveform,
                ac_mag,
                ac_phase_deg,
            });
        }
        b'D' => {
            if toks.len() < 4 {
                return Err(SimError::ParseError {
                    line: line_no,
                    message: "Diode requires `D<name> <anode> <cathode> <model>`".to_string(),
                });
            }
            let n_anode = netlist.intern_node(toks[1]);
            let n_cathode = netlist.intern_node(toks[2]);
            let model = toks[3].to_ascii_lowercase();
            audit_nodes(first, &toks[1..3], line_no, sink);
            if !netlist.diode_models.contains_key(&model) {
                report_undefined_model(
                    first,
                    toks[3],
                    "diode",
                    netlist.mosfet_models.contains_key(&model),
                    "MOSFET",
                    line_no,
                    sink,
                );
            }
            netlist
                .diode_models
                .entry(model.clone())
                .or_insert_with(|| DiodeModelParams {
                    name: toks[3].to_string(),
                    ..Default::default()
                });
            audit_element_tail(Elem::D, first, &toks[4..], &netlist.params, line_no, sink);
            let kv = extract_key_values(&toks[4..].join(" "), &netlist.params);
            // `area=` or the positional area right after the model name
            let positional_area = toks
                .get(4)
                .filter(|t| !t.contains('='))
                .and_then(|t| parse_spice_number(t, &netlist.params));
            let mult = instance_multiplier(&kv, first, line_no, sink);
            let area = kv.get("area").copied().or(positional_area).unwrap_or(1.0) * mult;
            if let Some(&m) = kv.get("m").filter(|&&m| m > 0.) {
                netlist.folded_m.insert(first.to_string(), m);
            }
            netlist.diodes.push(DiodeInstance {
                pj: kv.get("pj").copied().unwrap_or_default() * mult,
                name: first.to_string(),
                n_anode,
                n_cathode,
                model,
                area,
                temp: kv.get("temp").copied(),
                dtemp: kv.get("dtemp").copied(),
            });
        }
        b'M' => {
            if toks.len() < 6 {
                return Err(SimError::ParseError {
                    line: line_no,
                    message: "MOSFET requires `M<name> <nd> <ng> <ns> <nb> <model>`".to_string(),
                });
            }
            let n_drain = netlist.intern_node(toks[1]);
            let n_gate = netlist.intern_node(toks[2]);
            let n_source = netlist.intern_node(toks[3]);
            let n_bulk = netlist.intern_node(toks[4]);
            let model = toks[5].to_ascii_lowercase();
            audit_nodes(first, &toks[1..5], line_no, sink);
            if netlist.osdi_models.contains_key(&model) {
                let kv = extract_key_values(&toks[6..].join(" "), &netlist.params);
                let mult = instance_multiplier(&kv, first, line_no, sink);
                let mut params = kv.clone();
                state.mos_geometry.scale_instance(&mut params);
                params.remove("m");
                params.remove("temp");
                params.remove("dtemp");
                params.remove("wnflag");
                netlist.osdi_devices.push(OsdiDeviceInstance {
                    name: first.to_string(),
                    nodes: vec![n_drain, n_gate, n_source, n_bulk],
                    model,
                    params,
                    m: mult,
                    temp: kv.get("temp").copied(),
                    dtemp: kv.get("dtemp").copied(),
                });
                return Ok(());
            }
            if toks[5].contains('=') {
                sink.fatal(
                    line_no,
                    format!("{first}: `{}` is in the model-name position: a node (usually the bulk) is missing from the card", toks[5]),
                );
            } else if !netlist.mosfet_models.contains_key(&model) {
                report_undefined_model(
                    first,
                    toks[5],
                    "MOSFET",
                    netlist.diode_models.contains_key(&model),
                    "diode",
                    line_no,
                    sink,
                );
            }
            netlist
                .mosfet_models
                .entry(model.clone())
                .or_insert_with(|| MosfetModelParams {
                    name: toks[5].to_string(),
                    mos_type: if model.starts_with('p') {
                        MosfetType::Pmos
                    } else {
                        MosfetType::Nmos
                    },
                    ..Default::default()
                });
            audit_element_tail(Elem::M, first, &toks[6..], &netlist.params, line_no, sink);
            let mut kv = extract_key_values(&toks[6..].join(" "), &netlist.params);
            state.mos_geometry.scale_instance(&mut kv);
            let mult = instance_multiplier(&kv, first, line_no, sink);
            let w = kv.get("w").copied();
            let l = kv.get("l").copied();
            if let Some(l_val) = l {
                if l_val <= 0.0 {
                    sink.warn(
                        line_no,
                        code::MALFORMED_INPUT,
                        format!("{first}: L={l_val:.4e} is not positive; SPICE rejects non-positive channel length"),
                    );
                }
            }
            netlist.mosfets.push(MosfetInstance {
                name: first.to_string(),
                n_drain,
                n_gate,
                n_source,
                n_bulk,
                model,
                w,
                l,
                m: mult,
                temp: kv.get("temp").copied(),
                dtemp: kv.get("dtemp").copied(),
                geom: MosGeometry {
                    ad: kv.get("ad").copied(),
                    as_: kv.get("as").copied(),
                    pd: kv.get("pd").copied(),
                    ps: kv.get("ps").copied(),
                    nrd: kv.get("nrd").copied(),
                    nrs: kv.get("nrs").copied(),
                },
            });
        }
        b'Q' => {
            if toks.len() < 5 {
                return Err(SimError::ParseError {
                    line: line_no,
                    message: "BJT requires `Q<name> <nc> <nb> <ne> [<ns> [<nt>]] <model>`"
                        .to_string(),
                });
            }
            // Check whether this Q instance references a loaded OpenVAF OSDI compact model
            // (3-, 4-, or 5-terminal VBIC/MEXTRAM/HICUM, e.g. IHP `npn13G2` `vbic13_5t`).
            let first_kv_pos = assignment_start(&toks);
            let osdi_model_idx = (4..first_kv_pos).rev().find(|&idx| {
                netlist
                    .osdi_models
                    .contains_key(&toks[idx].to_ascii_lowercase())
            });
            if let Some(model_idx) = osdi_model_idx {
                audit_nodes(first, &toks[1..model_idx], line_no, sink);
                let model = toks[model_idx].to_ascii_lowercase();
                let nodes: Vec<usize> = toks[1..model_idx]
                    .iter()
                    .map(|n| netlist.intern_node(n))
                    .collect();
                let kv = extract_key_values(&toks[model_idx + 1..].join(" "), &netlist.params);
                let mult = instance_multiplier(&kv, first, line_no, sink);
                let mut params = kv.clone();
                params.remove("m");
                params.remove("temp");
                params.remove("dtemp");
                netlist.osdi_devices.push(OsdiDeviceInstance {
                    name: first.to_string(),
                    nodes,
                    model,
                    params,
                    m: mult,
                    temp: kv.get("temp").copied(),
                    dtemp: kv.get("dtemp").copied(),
                });
                return Ok(());
            }
            let n_collector = netlist.intern_node(toks[1]);
            let n_base = netlist.intern_node(toks[2]);
            let n_emitter = netlist.intern_node(toks[3]);
            // Disambiguate 3-terminal vs 4-terminal (substrate) BJT using defined `.model` names.
            let t4_key = toks[4].to_ascii_lowercase();
            let (n_substrate, model_idx) = if netlist.bjt_models.contains_key(&t4_key) {
                (None, 4usize)
            } else if toks.len() >= 6
                && netlist
                    .bjt_models
                    .contains_key(&toks[5].to_ascii_lowercase())
            {
                (Some(netlist.intern_node(toks[4])), 5usize)
            } else {
                (None, 4usize)
            };
            audit_nodes(first, &toks[1..model_idx], line_no, sink);
            let model = toks[model_idx].to_ascii_lowercase();
            if !netlist.bjt_models.contains_key(&model) {
                report_undefined_model(
                    first,
                    toks[model_idx],
                    "BJT",
                    netlist.mosfet_models.contains_key(&model)
                        || netlist.diode_models.contains_key(&model),
                    "non-BJT",
                    line_no,
                    sink,
                );
                netlist
                    .bjt_models
                    .entry(model.clone())
                    .or_insert_with(|| BjtModelParams {
                        name: toks[model_idx].to_string(),
                        ..Default::default()
                    });
            }
            let tail = &toks[model_idx + 1..];
            audit_element_tail(Elem::Q, first, tail, &netlist.params, line_no, sink);
            let kv = extract_key_values(&tail.join(" "), &netlist.params);
            let pos_area = tail
                .first()
                .filter(|t| !t.contains('='))
                .and_then(|t| parse_spice_number(t, &netlist.params));
            let area = kv.get("area").copied().or(pos_area).unwrap_or(1.0)
                * instance_multiplier(&kv, first, line_no, sink);
            if let Some(&m) = kv.get("m").filter(|&&m| m > 0.) {
                netlist.folded_m.insert(first.to_string(), m);
            }
            netlist.bjts.push(BjtInstance {
                name: first.to_string(),
                n_collector,
                n_base,
                n_emitter,
                n_substrate,
                model,
                area,
                temp: kv.get("temp").copied(),
                dtemp: kv.get("dtemp").copied(),
            });
        }
        b'J' => {
            if toks.len() < 5 {
                return Err(SimError::ParseError {
                    line: line_no,
                    message: "JFET requires `J<name> <nd> <ng> <ns> <model>`".to_string(),
                });
            }
            let n_drain = netlist.intern_node(toks[1]);
            let n_gate = netlist.intern_node(toks[2]);
            let n_source = netlist.intern_node(toks[3]);
            audit_nodes(first, &toks[1..4], line_no, sink);
            let model = toks[4].to_ascii_lowercase();
            if !netlist.jfet_models.contains_key(&model) {
                report_undefined_model(
                    first,
                    toks[4],
                    "JFET",
                    netlist.mosfet_models.contains_key(&model)
                        || netlist.mesfet_models.contains_key(&model),
                    "non-JFET",
                    line_no,
                    sink,
                );
                netlist
                    .jfet_models
                    .entry(model.clone())
                    .or_insert_with(|| JfetModelParams {
                        name: toks[4].to_string(),
                        ..Default::default()
                    });
            }
            let tail = &toks[5..];
            audit_element_tail(Elem::J, first, tail, &netlist.params, line_no, sink);
            let kv = extract_key_values(&tail.join(" "), &netlist.params);
            let pos_area = tail
                .first()
                .filter(|t| !t.contains('='))
                .and_then(|t| parse_spice_number(t, &netlist.params));
            let area = kv.get("area").copied().or(pos_area).unwrap_or(1.0)
                * instance_multiplier(&kv, first, line_no, sink);
            netlist.jfets.push(JfetInstance {
                name: first.to_string(),
                n_drain,
                n_gate,
                n_source,
                model,
                area,
                temp: kv.get("temp").copied(),
                dtemp: kv.get("dtemp").copied(),
            });
        }
        b'Z' => {
            if toks.len() < 5 {
                return Err(SimError::ParseError {
                    line: line_no,
                    message: "MESFET requires `Z<name> <nd> <ng> <ns> <model>`".to_string(),
                });
            }
            let n_drain = netlist.intern_node(toks[1]);
            let n_gate = netlist.intern_node(toks[2]);
            let n_source = netlist.intern_node(toks[3]);
            audit_nodes(first, &toks[1..4], line_no, sink);
            let model = toks[4].to_ascii_lowercase();
            if !netlist.mesfet_models.contains_key(&model) {
                report_undefined_model(
                    first,
                    toks[4],
                    "MESFET",
                    netlist.jfet_models.contains_key(&model),
                    "JFET",
                    line_no,
                    sink,
                );
                netlist
                    .mesfet_models
                    .entry(model.clone())
                    .or_insert_with(|| MesfetModelParams {
                        name: toks[4].to_string(),
                        ..Default::default()
                    });
            }
            let tail = &toks[5..];
            audit_element_tail(Elem::Z, first, tail, &netlist.params, line_no, sink);
            let kv = extract_key_values(&tail.join(" "), &netlist.params);
            let pos_area = tail
                .first()
                .filter(|t| !t.contains('='))
                .and_then(|t| parse_spice_number(t, &netlist.params));
            let area = kv.get("area").copied().or(pos_area).unwrap_or(1.0)
                * instance_multiplier(&kv, first, line_no, sink);
            netlist.mesfets.push(MesfetInstance {
                name: first.to_string(),
                n_drain,
                n_gate,
                n_source,
                model,
                area,
                temp: kv.get("temp").copied(),
                dtemp: kv.get("dtemp").copied(),
            });
        }
        b'S' => {
            if toks.len() < 6 {
                return Err(SimError::ParseError {
                    line: line_no,
                    message: "Voltage-controlled switch requires `S<name> <n+> <n-> <nc+> <nc-> <model> [ON|OFF]`".to_string(),
                });
            }
            let n_pos = netlist.intern_node(toks[1]);
            let n_neg = netlist.intern_node(toks[2]);
            let nc_pos = netlist.intern_node(toks[3]);
            let nc_neg = netlist.intern_node(toks[4]);
            audit_nodes(first, &toks[1..5], line_no, sink);
            let model = toks[5].to_ascii_lowercase();
            if !netlist.switch_models.contains_key(&model) {
                report_undefined_model(first, toks[5], "SW", false, "", line_no, sink);
                netlist
                    .switch_models
                    .entry(model.clone())
                    .or_insert_with(|| SwitchModelParams {
                        name: toks[5].to_string(),
                        ..Default::default()
                    });
            }
            let init_on = toks.get(6).is_some_and(|t| t.eq_ignore_ascii_case("on"));
            netlist.switches.push(SwitchInstance {
                name: first.to_string(),
                n_pos,
                n_neg,
                nc_pos,
                nc_neg,
                model,
                init_on,
            });
        }
        b'W' => {
            if toks.len() < 5 {
                return Err(SimError::ParseError {
                    line: line_no,
                    message: "Current-controlled switch requires `W<name> <n+> <n-> <vname> <model> [ON|OFF]`".to_string(),
                });
            }
            let n_pos = netlist.intern_node(toks[1]);
            let n_neg = netlist.intern_node(toks[2]);
            audit_nodes(first, &toks[1..3], line_no, sink);
            let control = toks[3].to_string();
            state
                .controls
                .push((line_no, first.to_string(), control.clone(), b'V'));
            let model = toks[4].to_ascii_lowercase();
            if !netlist.switch_models.contains_key(&model) {
                report_undefined_model(first, toks[4], "CSW", false, "", line_no, sink);
                netlist
                    .switch_models
                    .entry(model.clone())
                    .or_insert_with(|| SwitchModelParams {
                        name: toks[4].to_string(),
                        is_current: true,
                        ..Default::default()
                    });
            }
            let init_on = toks.get(5).is_some_and(|t| t.eq_ignore_ascii_case("on"));
            netlist.cswitches.push(CurrentSwitchInstance {
                name: first.to_string(),
                n_pos,
                n_neg,
                control,
                model,
                init_on,
            });
        }
        b'B' => {
            if toks.len() < 4 {
                return Err(SimError::ParseError {
                    line: line_no,
                    message: "Behavioral source requires `B<name> <n+> <n-> V|I = <expr>`"
                        .to_string(),
                });
            }
            let n_pos = netlist.intern_node(toks[1]);
            let n_neg = netlist.intern_node(toks[2]);
            audit_nodes(first, &toks[1..3], line_no, sink);
            let rest = toks[3..].join(" ");
            let trimmed = rest.trim();
            let (is_voltage, expr_raw) = if let Some(after) = trimmed
                .strip_prefix('v')
                .or_else(|| trimmed.strip_prefix('V'))
                .and_then(|s| s.trim_start().strip_prefix('='))
            {
                (true, after.trim())
            } else if let Some(after) = trimmed
                .strip_prefix('i')
                .or_else(|| trimmed.strip_prefix('I'))
                .and_then(|s| s.trim_start().strip_prefix('='))
            {
                (false, after.trim())
            } else {
                return Err(SimError::ParseError {
                    line: line_no,
                    message: format!(
                        "{first}: behavioral source must specify `V = <expr>` or `I = <expr>`"
                    ),
                });
            };
            let expr = crate::expr::unwrap_delimiters(expr_raw).trim().to_string();
            if expr.is_empty() {
                return Err(SimError::ParseError {
                    line: line_no,
                    message: format!("{first}: empty behavioral expression"),
                });
            }
            netlist.behaviors.push(BehaviorInstance {
                name: first.to_string(),
                n_pos,
                n_neg,
                is_voltage,
                expr,
            });
        }
        b'T' => {
            if toks.len() < 6 {
                return Err(SimError::ParseError {
                    line: line_no,
                    message: "Transmission line requires `T<name> <n1+> <n1-> <n2+> <n2-> Z0=<z0> TD=<td>`".to_string(),
                });
            }
            let p1_pos = netlist.intern_node(toks[1]);
            let p1_neg = netlist.intern_node(toks[2]);
            let p2_pos = netlist.intern_node(toks[3]);
            let p2_neg = netlist.intern_node(toks[4]);
            audit_nodes(first, &toks[1..5], line_no, sink);
            let kv = extract_key_values(&toks[5..].join(" "), &netlist.params);
            let z0 = kv
                .get("z0")
                .or_else(|| kv.get("zo"))
                .copied()
                .ok_or_else(|| SimError::ParseError {
                    line: line_no,
                    message: format!("{first}: transmission line requires `Z0=<impedance>`"),
                })?;
            if !(z0 > 0.0 && z0.is_finite()) {
                return Err(SimError::ParseError {
                    line: line_no,
                    message: format!("{first}: Z0={z0} must be positive"),
                });
            }
            let td = if let Some(&td) = kv.get("td") {
                td
            } else if let Some(&freq) = kv.get("f") {
                let nl = kv.get("nl").copied().unwrap_or(0.25);
                if freq <= 0.0 || !freq.is_finite() {
                    return Err(SimError::ParseError {
                        line: line_no,
                        message: format!("{first}: F={freq} must be positive"),
                    });
                }
                nl / freq
            } else {
                return Err(SimError::ParseError {
                    line: line_no,
                    message: format!(
                        "{first}: transmission line requires `TD=<delay>` or `F=<freq>`"
                    ),
                });
            };
            if !(td > 0.0 && td.is_finite()) {
                return Err(SimError::ParseError {
                    line: line_no,
                    message: format!("{first}: TD={td} must be positive"),
                });
            }
            netlist.tlines.push(TlineInstance {
                name: first.to_string(),
                p1_pos,
                p1_neg,
                p2_pos,
                p2_neg,
                z0,
                td,
            });
        }
        b'O' => {
            if toks.len() < 6 {
                return Err(SimError::ParseError {
                    line: line_no,
                    message:
                        "Lossy transmission line requires `O<name> <n1+> <n1-> <n2+> <n2-> <model>`"
                            .to_string(),
                });
            }
            let p1_pos = netlist.intern_node(toks[1]);
            let p1_neg = netlist.intern_node(toks[2]);
            let p2_pos = netlist.intern_node(toks[3]);
            let p2_neg = netlist.intern_node(toks[4]);
            audit_nodes(first, &toks[1..5], line_no, sink);
            let model = toks[5].to_ascii_lowercase();
            if !netlist.ltra_models.contains_key(&model) {
                report_undefined_model(first, toks[5], "LTRA", false, "", line_no, sink);
                netlist
                    .ltra_models
                    .entry(model.clone())
                    .or_insert_with(|| LtraModelParams {
                        name: toks[5].to_string(),
                        ..Default::default()
                    });
            }
            netlist.ltras.push(LtraInstance {
                name: first.to_string(),
                p1_pos,
                p1_neg,
                p2_pos,
                p2_neg,
                model,
            });
        }
        b'N' => {
            // OpenVAF OSDI device card: `N<name> <n1> ... <nk> <model> [k=v ...]`
            if toks.len() < 3 {
                return Err(SimError::ParseError {
                    line: line_no,
                    message: "OSDI device requires `N<name> <nodes...> <model> [params...]`"
                        .to_string(),
                });
            }
            let first_kv_pos = assignment_start(&toks);
            if first_kv_pos < 3 {
                return Err(SimError::ParseError {
                    line: line_no,
                    message: format!(
                        "{first}: OSDI device needs at least one node and a model name"
                    ),
                });
            }
            let model_idx = first_kv_pos - 1;
            let model = toks[model_idx].to_ascii_lowercase();
            if !netlist.osdi_models.contains_key(&model) {
                report_undefined_model(first, toks[model_idx], "OSDI", false, "", line_no, sink);
                return Ok(());
            }
            audit_nodes(first, &toks[1..model_idx], line_no, sink);
            let nodes: Vec<usize> = toks[1..model_idx]
                .iter()
                .map(|n| netlist.intern_node(n))
                .collect();
            let kv = extract_key_values(&toks[first_kv_pos..].join(" "), &netlist.params);
            let mult = instance_multiplier(&kv, first, line_no, sink);
            let mut params = kv.clone();
            params.remove("m");
            params.remove("temp");
            params.remove("dtemp");
            netlist.osdi_devices.push(OsdiDeviceInstance {
                name: first.to_string(),
                nodes,
                model,
                params,
                m: mult,
                temp: kv.get("temp").copied(),
                dtemp: kv.get("dtemp").copied(),
            });
        }
        b'Y' => {
            // Touchstone linear N-port block: `Y<name> <nodes...> file="<path.sNp>"`
            let mut file_raw: Option<String> = None;
            let mut node_toks: Vec<&str> = Vec::new();
            let mut ti = 1;
            while ti < toks.len() {
                let t = toks[ti];
                let tl = t.to_ascii_lowercase();
                if let Some(rest) = tl.strip_prefix("file=") {
                    let raw_val = &t[t.len() - rest.len()..];
                    file_raw = Some(
                        raw_val
                            .trim()
                            .trim_matches('"')
                            .trim_matches('\'')
                            .to_string(),
                    );
                    ti += 1;
                    continue;
                }
                if tl == "file" {
                    if let Some(next_tok) = toks.get(ti + 1) {
                        file_raw = Some(
                            next_tok
                                .trim()
                                .trim_matches('"')
                                .trim_matches('\'')
                                .to_string(),
                        );
                        ti += 2;
                        continue;
                    }
                }
                if t.contains('=') {
                    ti += 1;
                    continue;
                }
                node_toks.push(t);
                ti += 1;
            }
            let Some(raw_path) = file_raw.filter(|s| !s.is_empty()) else {
                return Err(SimError::ParseError {
                    line: line_no,
                    message: format!(
                        "{first}: Touchstone N-port requires `Y<name> <nodes...> file=\"<path.sNp>\"`"
                    ),
                });
            };
            if node_toks.is_empty() {
                return Err(SimError::ParseError {
                    line: line_no,
                    message: format!("{first}: Touchstone N-port requires at least one node"),
                });
            }
            audit_nodes(first, &node_toks, line_no, sink);
            let nodes: Vec<usize> = node_toks.iter().map(|n| netlist.intern_node(n)).collect();
            let p = std::path::Path::new(&raw_path);
            let resolved = if p.is_absolute() {
                raw_path
            } else if let Some(dir) = &state.deck_dir {
                dir.join(p).to_string_lossy().into_owned()
            } else {
                raw_path
            };
            netlist.touchstone_nports.push(TouchstoneNPortInstance {
                name: first.to_string(),
                nodes,
                file_path: resolved,
            });
        }
        _ => {
            return Err(SimError::ParseError {
                line: line_no,
                message: format!("Unsupported device card `{first}`"),
            });
        }
    }
    Ok(())
}

/// `POLY(<n>)` of a controlled-source card (`POLY(1)`, `poly (1)`, ...): the dimension and the index of the token
/// after it.
fn poly_dimension(toks: &[&str]) -> Option<(usize, usize)> {
    let t = toks.get(3)?.to_ascii_lowercase();
    let rest = t.strip_prefix("poly")?;
    let (arg, next) = if rest.is_empty() {
        (toks.get(4)?.to_string(), 5)
    } else {
        (rest.to_string(), 4)
    };
    let dim = arg
        .trim_start_matches('(')
        .trim_end_matches(')')
        .trim()
        .parse()
        .ok()?;
    Some((dim, next))
}

/// Resistance of a semiconductor resistor `R<name> n+ n- <model> l=<L> [w=<W>]`.
fn semiconductor_resistance(
    name: &str,
    m: &ResistorModel,
    kv: &FxHashMap<String, f64>,
    line: usize,
) -> SimResult<f64> {
    let err = |message: String| SimError::ParseError { line, message };
    let l = kv.get("l").copied().ok_or_else(|| {
        err(format!(
            "{name}: a semiconductor resistor needs its length `l=`"
        ))
    })?;
    if m.rsh <= 0.0 {
        return Err(err(format!(
            "{name}: the resistor model has no positive sheet resistance RSH"
        )));
    }
    let w = kv.get("w").copied().unwrap_or(m.defw) - 2.0 * m.narrow;
    let l = l - 2.0 * m.short;
    if w <= 0.0 || l <= 0.0 {
        return Err(err(format!(
            "{name}: effective width {w:e} m / length {l:e} m is not positive"
        )));
    }
    Ok(m.rsh * l / w)
}

/// Capacitance of a semiconductor capacitor `C<name> n+ n- <model> l=<L> [w=<W>]`.
fn semiconductor_capacitance(
    name: &str,
    m: &CapacitorModel,
    kv: &FxHashMap<String, f64>,
    line: usize,
) -> SimResult<f64> {
    let err = |message: String| SimError::ParseError { line, message };
    let l = kv.get("l").copied().ok_or_else(|| {
        err(format!(
            "{name}: a semiconductor capacitor needs its length `l=`"
        ))
    })?;
    let w = kv.get("w").copied().unwrap_or(m.defw) - m.narrow;
    let l = l - m.short;
    if w <= 0.0 || l <= 0.0 {
        return Err(err(format!(
            "{name}: effective width {w:e} m / length {l:e} m is not positive"
        )));
    }
    Ok(m.cj * w * l + 2.0 * m.cjsw * (w + l))
}

/// The instance multiplier `m=` (number of parallel copies, default 1). A non-positive value is refused with a
/// diagnostic and treated as 1.
fn instance_multiplier(
    kv: &FxHashMap<String, f64>,
    name: &str,
    line: usize,
    sink: &mut DiagSink,
) -> f64 {
    match kv.get("m").copied() {
        None => 1.0,
        Some(m) if m > 0.0 && m.is_finite() => m,
        Some(m) => {
            sink.warn(
                line,
                code::MALFORMED_INPUT,
                format!("{name}: multiplier m={m} is not positive; m=1 is used (SPICE rejects it)"),
            );
            1.0
        }
    }
}

/// A device names a model that has no `.model` card of the right type: the reader silently substitutes defaults.
fn report_undefined_model(
    device: &str,
    model: &str,
    dev_kind: &str,
    declared_as_other: bool,
    other_kind: &str,
    line: usize,
    sink: &mut DiagSink,
) {
    if declared_as_other {
        sink.fatal(
            line,
            format!("{device}: {dev_kind} uses model `{model}`, which is declared as a {other_kind} model (SPICE rejects the mismatch)"),
        );
    } else {
        sink.fatal(
            line,
            format!(
                "{device}: model `{model}` is not defined (no `.model` card of a supported type)"
            ),
        );
    }
}
