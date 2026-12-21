// SPDX-License-Identifier: Apache-2.0
//! Small-signal frequency-domain AC (`.ac`) and adjoint Noise (`.noise`) analysis engine.
//!
//! At the converged DC operating point $x_{\text{op}}$, the circuit linearizes to:
//! $$Y(j\omega) = G + j\omega C, \qquad \omega = 2\pi f,$$
//! where $G = \partial f / \partial x|_{x_{\text{op}}}$ is the exact DC MNA conductance Jacobian
//! and $C = \partial q / \partial x|_{x_{\text{op}}}$ gathers all linear and nonlinear reactive
//! elements (capacitors, inductors, mutual couplings, junction & diffusion capacitances, Meyer
//! gate capacitances, BJT/JFET/MESFET charges, and OpenVAF OSDI reactive Jacobians), augmented
//! with exact frequency-domain ABCD port equations for lossless (`T`) and lossy (`O`) transmission
//! lines.
//!
//! Symbolic sparse LU is performed once over the unified sparsity pattern $G \cup C$, and every
//! frequency point executes a fast numeric complex sparse LU factorization (`faer::c64`).
//! For `.noise`, the same factorization solves the adjoint system
//! $Y(j\omega)^T \lambda(j\omega) = e_{\text{out+}} - e_{\text{out-}}$ in a single triangular
//! back-substitution, accumulating thermal, shot, flicker, and OSDI noise PSDs across all devices.

use std::collections::BTreeMap;

use faer::complex_native::c64;
use faer::dyn_stack::{GlobalPodBuffer, PodStack};
use faer::sparse::linalg::lu::{
    factorize_symbolic_lu, LuRef, LuSymbolicParams, NumericLu, SymbolicLu,
};
use faer::sparse::{SparseColMatRef, SymbolicSparseColMatRef};
use faer::{Mat, Parallelism};
use rustspice_core::{
    AcSweepType, CompiledTopology, ComputeBackend, DeviceSoaBuffer, SimError, SimResult,
};
use serde::Serialize;

use crate::linear::AdaptiveSparseSolver;
mod metrics;
use crate::adjoint::parameters::Param;
use crate::nonlinear::NonlinearSolver;
pub use metrics::{SpBlockGradient, SpFrequencyAdjoints, SpMetric, SpMetricAdjoints};

/// Boltzmann constant (J/K, SI 2019 / ngspice-47).
const K_BOLTZMANN: f64 = 1.380_649e-23;
/// IEEE standard reference noise temperature $T_0 = 290.0\text{ K}$.
const T0_NOISE_K: f64 = 290.0;
/// Elementary charge (C, SI 2019 / ngspice-47).
const Q_ELECTRON: f64 = 1.602_176_634e-19;

/// Complex solution of a `.ac` frequency sweep.
#[derive(Clone, Debug)]
pub struct AcResult {
    /// Sweep frequencies in Hz.
    pub frequencies: Vec<f64>,
    /// Complex MNA solution vectors `[freq_idx][unknown_idx] = (re, im)`.
    pub solutions: Vec<Vec<(f64, f64)>>,
}

/// Output of a `.noise` spectral and integrated noise analysis.
#[derive(Clone, Debug)]
pub struct NoiseResult {
    /// Sweep frequencies in Hz.
    pub frequencies: Vec<f64>,
    /// Output-referred voltage noise spectral density ($\text{V}/\sqrt{\text{Hz}}$).
    pub onoise_spectrum: Vec<f64>,
    /// Input-referred voltage/current noise spectral density ($\text{V}/\sqrt{\text{Hz}}$ or $\text{A}/\sqrt{\text{Hz}}$).
    pub inoise_spectrum: Vec<f64>,
    /// Integrated total RMS output noise over $[f_{\text{start}}, f_{\text{stop}}]$ (V).
    pub onoise_total: f64,
    /// Integrated total RMS input-referred noise over $[f_{\text{start}}, f_{\text{stop}}]$ (V or A).
    pub inoise_total: f64,
}

/// Exact analytical circuit sensitivity $\partial S_{q,p}(\omega) / \partial Y_{\text{EM}}^{(k)}[a,b]$
/// of every circuit S-parameter with respect to every entry of Touchstone N-port block `name`.
#[derive(Clone, Debug, Serialize)]
pub struct NPortSAdjoint {
    pub name: String,
    pub block_ports: usize,
    /// Row-major `[s_row * circuit_ports + s_col][em_row * block_ports + em_col] = (re, im)`.
    pub ds_dy: Vec<Vec<(f64, f64)>>,
}

/// Output of a multi-port RF S-parameter, Rollett stability, Noise Figure, and EM-adjoint `.sp` analysis.
#[derive(Clone, Debug, Serialize)]
pub struct SpResult {
    /// Sweep frequencies in Hz.
    pub frequencies: Vec<f64>,
    /// Number of circuit RF ports $N \ge 1$.
    pub num_ports: usize,
    /// Per-port reference impedance $Z_{0,p}$ ($\Omega$).
    pub z0_ohm: Vec<f64>,
    /// Imaginary reference impedances, omitted for real power-wave references.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub z0_imag_ohm: Vec<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mixed_mode: Option<MixedMode>,
    /// Row-major $N \times N$ complex S-parameter matrices `[freq_idx][r * N + c] = (re, im)`.
    pub s_matrices: Vec<Vec<(f64, f64)>>,
    /// 2-port Rollett stability factor $K(f)$ (empty if `num_ports != 2`).
    pub rollett_k: Vec<f64>,
    /// 2-port stability measure $B_{1f}(f) = 1 + |S_{11}|^2 - |S_{22}|^2 - |\Delta|^2$.
    pub b1f: Vec<f64>,
    /// 2-port Maximum Available / Stable Gain (dB).
    pub mag_msg_db: Vec<f64>,
    /// 2-port 50-Ohm Noise Figure $\text{NF}(f)$ (dB, empty if `donoise == false` or `num_ports != 2`).
    pub nf_db: Vec<f64>,
    /// 2-port Minimum Noise Figure $\text{NF}_{\min}(f)$ (dB).
    pub nf_min_db: Vec<f64>,
    /// 2-port Equivalent Noise Resistance $R_n(f)$ ($\Omega$).
    pub rn_ohm: Vec<f64>,
    /// 2-port Optimal Source Reflection Coefficient $\Gamma_{\text{opt}}(f) = (\text{re}, \text{im})$.
    pub gamma_opt: Vec<(f64, f64)>,
    /// Optional per-frequency exact circuit adjoint $\partial S / \partial Y_{\text{EM}}(\omega)$
    /// for every Touchstone N-port block in the netlist (`[freq_idx][block_idx]`).
    pub em_adjoints: Vec<Vec<NPortSAdjoint>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metric_adjoints: Option<SpMetricAdjoints>,
}

/// Power-normalized mixed-mode matrices in the requested pair order.
/// Each block is [frequency][output pair * pair count + input pair].
#[derive(Clone, Debug, Serialize)]
pub struct MixedMode {
    pub pairs: Vec<(usize, usize)>,
    pub sdd: Vec<Vec<(f64, f64)>>,
    pub scc: Vec<Vec<(f64, f64)>>,
    pub sdc: Vec<Vec<(f64, f64)>>,
    pub scd: Vec<Vec<(f64, f64)>>,
}

impl SpResult {
    /// Apply the orthonormal difference/sum transformation to equal-reference
    /// power waves. Pair indices are one-based in the sorted single-ended matrix.
    pub fn set_diff_pairs(&mut self, pairs: &[(usize, usize)]) -> SimResult<()> {
        if pairs.is_empty() {
            self.mixed_mode = None;
            if let Some(adj) = &mut self.metric_adjoints {
                adj.clear_pairs();
            }
            return Ok(());
        }
        let mut used = vec![false; self.num_ports];
        for &(p, n) in pairs {
            for i in [p, n] {
                if i == 0 || i > self.num_ports || used[i - 1] {
                    return Err(SimError::TopologyError(format!(
                        "invalid or repeated differential port {i}"
                    )));
                }
                used[i - 1] = true;
            }
            if self.z0_ohm[p - 1] != self.z0_ohm[n - 1]
                || self.z0_imag_ohm.get(p - 1) != self.z0_imag_ohm.get(n - 1)
            {
                return Err(SimError::TopologyError(
                    "mixed-mode port references must match within each pair".into(),
                ));
            }
        }
        let transform = |out_sign: f64, in_sign: f64| {
            self.s_matrices
                .iter()
                .map(|s| {
                    let mut matrix = Vec::with_capacity(pairs.len() * pairs.len());
                    let at = |r: usize, c: usize| {
                        let v = s[(r - 1) * self.num_ports + c - 1];
                        c64::new(v.0, v.1)
                    };
                    for &(a, b) in pairs {
                        for &(c, d) in pairs {
                            let v = at(a, c)
                                + at(a, d) * c64::new(in_sign, 0.0)
                                + (at(b, c) + at(b, d) * c64::new(in_sign, 0.0))
                                    * c64::new(out_sign, 0.0);
                            matrix.push((0.5 * v.re, 0.5 * v.im));
                        }
                    }
                    matrix
                })
                .collect()
        };
        self.mixed_mode = Some(MixedMode {
            pairs: pairs.to_vec(),
            sdd: transform(-1.0, -1.0),
            scc: transform(1.0, 1.0),
            sdc: transform(-1.0, 1.0),
            scd: transform(1.0, -1.0),
        });
        if let (Some(adj), Some(mm)) = (&mut self.metric_adjoints, &self.mixed_mode) {
            adj.set_pairs(mm, self.num_ports, &self.em_adjoints);
        }
        Ok(())
    }
}

/// Generates the SPICE frequency grid for `.ac` and `.noise` sweeps.
pub fn build_frequency_grid(
    sweep: AcSweepType,
    points: usize,
    fstart: f64,
    fstop: f64,
    max_points: u64,
) -> SimResult<Vec<f64>> {
    if !fstart.is_finite() || !fstop.is_finite() || fstart <= 0.0 || fstop < fstart {
        return Err(SimError::TopologyError(format!(
            "Invalid frequency sweep bounds: fstart={fstart:e}, fstop={fstop:e} (require 0 < fstart <= fstop)"
        )));
    }
    if points == 0 {
        return Err(SimError::TopologyError(
            "Frequency sweep point count must be >= 1".to_string(),
        ));
    }

    let mut freqs = Vec::new();
    match sweep {
        AcSweepType::Lin => {
            if points as u64 > max_points {
                return Err(SimError::ResourceLimit {
                    resource: "ac/noise points",
                    requested: points.to_string(),
                    limit: max_points.to_string(),
                    hint: "reduce point count or raise --max-points".to_string(),
                });
            }
            if points == 1 || (fstop - fstart).abs() <= 1e-30 * fstart {
                freqs.push(fstart);
            } else {
                let df = (fstop - fstart) / ((points - 1) as f64);
                for k in 0..points {
                    freqs.push(fstart + (k as f64) * df);
                }
            }
        }
        AcSweepType::Dec | AcSweepType::Oct => {
            let base = if sweep == AcSweepType::Dec {
                10.0_f64
            } else {
                2.0_f64
            };
            let mult = base.powf(1.0 / (points as f64));
            let mut k = 0u64;
            let limit = fstop * (1.0 + 1e-12);
            loop {
                let f = fstart * mult.powi(k as i32);
                if f > limit {
                    break;
                }
                if freqs.len() as u64 >= max_points {
                    return Err(SimError::ResourceLimit {
                        resource: "ac/noise points",
                        requested: format!(">{max_points}"),
                        limit: max_points.to_string(),
                        hint: "reduce point count or raise --max-points".to_string(),
                    });
                }
                freqs.push(f);
                k += 1;
                if k > 10_000_000 {
                    break;
                }
            }
        }
    }
    Ok(freqs)
}

/// Complex CSC sparse system built over the unified `G ∪ C` pattern.
pub(crate) struct ComplexAcSystem {
    dim: usize,
    col_ptr: Vec<usize>,
    row_idx: Vec<usize>,
    g_base: Vec<f64>,
    c_base: Vec<f64>,
    values: Vec<c64>,
    symbolic: SymbolicLu<usize>,
    numeric: NumericLu<usize, c64>,
    lu_stack: GlobalPodBuffer,
    solve_stack: GlobalPodBuffer,
    rhs_mat: Mat<c64>,
    /// Transmission line & Touchstone `.sNp` dynamic entry index maps (updated per frequency).
    port_reactances: Vec<(usize, f64)>,
    tline_slots: Vec<TlineAcSlots>,
    ltra_slots: Vec<LtraAcSlots>,
    nport_slots: Vec<TouchstoneAcSlots>,
}

struct TouchstoneAcSlots {
    name: String,
    ports: Vec<(usize, usize)>,
    network: std::sync::Arc<rustspice_core::TouchstoneNetwork>,
    /// For each `(p * n + q)` entry of $Y_{\text{EM}}(\omega)$, list of `(csc_slot_idx, sign)` pairs.
    entry_slots: Vec<Vec<(usize, f64)>>,
}

struct TlineAcSlots {
    z0: f64,
    td: f64,
    /// `(eq_row_slot_v1_pos, eq_row_slot_v1_neg, ...)` in `values`
    eq1_v2: Vec<(usize, f64)>,
    eq1_i2: usize,
    eq2_v2: Vec<(usize, f64)>,
    eq2_i2: usize,
}

struct LtraAcSlots {
    r: f64,
    l: f64,
    c: f64,
    g: f64,
    len: f64,
    eq1_v2: Vec<(usize, f64)>,
    eq1_i1: usize,
    eq1_i2: usize,
    eq2_v2: Vec<(usize, f64)>,
    eq2_i1: usize,
    eq2_i2: usize,
}

impl ComplexAcSystem {
    /// Builds the unified `G ∪ C` sparse structure at DC operating point `x_op`.
    fn assemble(topology: &mut CompiledTopology, x_op: &[f64]) -> SimResult<Self> {
        Self::assemble_with_ports(topology, x_op, &[])
    }

    /// Builds the unified `G ∪ C` sparse structure with optional RF port terminations `(branch_idx, z0)`.
    fn assemble_with_ports(
        topology: &mut CompiledTopology,
        x_op: &[f64],
        rf_ports: &[(usize, c64)],
    ) -> SimResult<Self> {
        Self::assemble_network(topology, x_op, rf_ports, true)
    }

    fn device_stamps(
        topology: &mut CompiledTopology,
        x_op: &[f64],
        small_signal: bool,
    ) -> SimResult<Vec<BTreeMap<usize, (f64, f64)>>> {
        let dim = topology.soa.mna_dim;
        let mut entries: Vec<BTreeMap<usize, (f64, f64)>> = vec![BTreeMap::new(); dim];

        // 1. Copy DC conductance Jacobian `G` from `topology.jacobian`.
        // Skip rows belonging to transmission-line branch equations (which are stamped in exact
        // frequency-domain ABCD form below).
        let mut tline_branch_rows = vec![false; dim];
        for tl in &topology.soa.ext.tlines {
            tline_branch_rows[tl.br1] = true;
            tline_branch_rows[tl.br2] = true;
        }
        for lt in &topology.soa.ext.ltra {
            tline_branch_rows[lt.br1] = true;
            tline_branch_rows[lt.br2] = true;
        }

        let jac = &topology.jacobian;
        for col in 0..dim {
            for idx in jac.col_ptr[col]..jac.col_ptr[col + 1] {
                let row = jac.row_idx[idx];
                if tline_branch_rows[row] {
                    continue;
                }
                let val = jac.values[idx];
                entries[col].entry(row).or_insert((0.0, 0.0)).0 += val;
            }
        }

        let add_c_2pin =
            |entries: &mut [BTreeMap<usize, (f64, f64)>], p: usize, n: usize, cap: f64| {
                if cap == 0.0 {
                    return;
                }
                if p > 0 {
                    let ip = p - 1;
                    entries[ip].entry(ip).or_insert((0.0, 0.0)).1 += cap;
                    if n > 0 {
                        let in_ = n - 1;
                        entries[in_].entry(ip).or_insert((0.0, 0.0)).1 -= cap;
                    }
                }
                if n > 0 {
                    let in_ = n - 1;
                    entries[in_].entry(in_).or_insert((0.0, 0.0)).1 += cap;
                    if p > 0 {
                        let ip = p - 1;
                        entries[ip].entry(in_).or_insert((0.0, 0.0)).1 -= cap;
                    }
                }
            };

        let soa = &mut topology.soa;
        let vt = soa.temp_vt;

        // 2. Linear capacitors: `+jωC`
        for i in 0..soa.cap_names.len() {
            add_c_2pin(
                &mut entries,
                soa.cap_n_pos[i],
                soa.cap_n_neg[i],
                soa.cap_capacitance[i],
            );
        }

        // 3. Linear inductors: branch row `v+ - v- - jωL * i = 0` -> `-L` on `(br, br)`
        for i in 0..soa.ind_names.len() {
            let br = soa.ind_branch_idx[i];
            entries[br].entry(br).or_insert((0.0, 0.0)).1 -= soa.ind_inductance[i];
        }

        // 4. Mutual inductors: `-jωM` on `(br_a, br_b)` and `(br_b, br_a)`
        for mu in &soa.ext.mutual {
            let br_a = soa.ind_branch_idx[mu.ind_a];
            let br_b = soa.ind_branch_idx[mu.ind_b];
            entries[br_b].entry(br_a).or_insert((0.0, 0.0)).1 -= mu.m;
            entries[br_a].entry(br_b).or_insert((0.0, 0.0)).1 -= mu.m;
        }

        // HB obtains nonlinear charge and its derivative at each phase.
        if small_signal {
            // 5. Plain diode junction & transit-time capacitances
            for i in 0..soa.diode_names.len() {
                let cjo = soa.diode_cjo[i];
                let tt = soa.diode_tt[i];
                if cjo > 0.0 || tt > 0.0 {
                    let vd = soa.diode_vd[i];
                    let vj = soa.diode_vj[i].max(1e-3);
                    let m = soa.diode_m[i];
                    let c_dep = if cjo > 0.0 {
                        let fc = 0.5;
                        if vd < fc * vj {
                            cjo * (1.0 - vd / vj).powf(-m)
                        } else {
                            let f1 = (1.0 - fc).powf(-(1.0 + m));
                            cjo * f1 * (1.0 - fc * (1.0 + m) + m * vd / vj)
                        }
                    } else {
                        0.0
                    };
                    let c_diff = tt * (soa.diode_gd[i] - soa.gmin).max(0.0);
                    add_c_2pin(
                        &mut entries,
                        soa.diode_anode[i],
                        soa.diode_cathode[i],
                        c_dep + c_diff,
                    );
                }
            }

            // 6. Extended junctions, Meyer gate caps, BJTs, JFETs/MESFETs
            for j in &soa.ext.junctions {
                if j.stores_charge() {
                    let (_, c) = j.charge_at(j.voltage(x_op), vt);
                    add_c_2pin(&mut entries, j.anode, j.cathode, c);
                }
            }
            for mc in &soa.ext.meyer {
                let caps = mc.capacitances(x_op);
                for (k, other) in [mc.source, mc.drain, mc.bulk].into_iter().enumerate() {
                    add_c_2pin(&mut entries, mc.gate, other, caps[k]);
                }
            }
            for q in &soa.ext.bjts {
                if q.stores_charge() {
                    let (vbe, vbc) = q.raw_voltages(x_op);
                    let ((_, cbe), (_, cbc)) = q.charges_at(vbe, vbc, vt);
                    add_c_2pin(&mut entries, q.base, q.emitter, cbe);
                    add_c_2pin(&mut entries, q.base, q.collector, cbc);
                }
            }
            for f in &soa.ext.fets {
                if f.stores_charge() {
                    let (vgs, vgd) = f.raw_voltages(x_op);
                    let ((_, cgs), (_, cgd)) = f.charges_at(vgs, vgd);
                    add_c_2pin(&mut entries, f.gate, f.source, cgs);
                    add_c_2pin(&mut entries, f.gate, f.drain, cgd);
                }
            }

            // 7. Live OpenVAF OSDI reactive Jacobians
            for dev in &mut soa.ext.osdi {
                for (r, c, val) in dev.eval_ac_capacitance(x_op)? {
                    entries[c].entry(r).or_insert((0.0, 0.0)).1 += val;
                }
            }
        }
        Ok(entries)
    }

    pub(crate) fn assemble_network(
        topology: &mut CompiledTopology,
        x_op: &[f64],
        rf_ports: &[(usize, c64)],
        small_signal: bool,
    ) -> SimResult<Self> {
        let mut entries = Self::device_stamps(topology, x_op, small_signal)?;
        let dim = topology.soa.mna_dim;
        let soa = &topology.soa;
        // 8. Reserve structural entries for transmission-line AC ABCD equations:
        //    Eq1 (br1): V1 - cosh(gl)*V2 + Zc*sinh(gl)*I2 = 0
        //    Eq2 (br2): -(1/Zc)*sinh(gl)*V2 + I1 + cosh(gl)*I2 = 0
        for tl in &soa.ext.tlines {
            if tl.p1_pos > 0 {
                entries[tl.p1_pos - 1].entry(tl.br1).or_insert((0.0, 0.0)).0 += 1.0;
            }
            if tl.p1_neg > 0 {
                entries[tl.p1_neg - 1].entry(tl.br1).or_insert((0.0, 0.0)).0 -= 1.0;
            }
            if tl.p2_pos > 0 {
                entries[tl.p2_pos - 1].entry(tl.br1).or_insert((0.0, 0.0));
                entries[tl.p2_pos - 1].entry(tl.br2).or_insert((0.0, 0.0));
            }
            if tl.p2_neg > 0 {
                entries[tl.p2_neg - 1].entry(tl.br1).or_insert((0.0, 0.0));
                entries[tl.p2_neg - 1].entry(tl.br2).or_insert((0.0, 0.0));
            }
            entries[tl.br1].entry(tl.br2).or_insert((0.0, 0.0)).0 += 1.0;
            entries[tl.br2].entry(tl.br1).or_insert((0.0, 0.0));
            entries[tl.br2].entry(tl.br2).or_insert((0.0, 0.0));
        }
        for lt in &soa.ext.ltra {
            if lt.p1_pos > 0 {
                entries[lt.p1_pos - 1].entry(lt.br1).or_insert((0.0, 0.0)).0 += 1.0;
            }
            if lt.p1_neg > 0 {
                entries[lt.p1_neg - 1].entry(lt.br1).or_insert((0.0, 0.0)).0 -= 1.0;
            }
            if lt.p2_pos > 0 {
                entries[lt.p2_pos - 1].entry(lt.br1).or_insert((0.0, 0.0));
                entries[lt.p2_pos - 1].entry(lt.br2).or_insert((0.0, 0.0));
            }
            if lt.p2_neg > 0 {
                entries[lt.p2_neg - 1].entry(lt.br1).or_insert((0.0, 0.0));
                entries[lt.p2_neg - 1].entry(lt.br2).or_insert((0.0, 0.0));
            }
            entries[lt.br1].entry(lt.br1).or_insert((0.0, 0.0));
            entries[lt.br1].entry(lt.br2).or_insert((0.0, 0.0));
            entries[lt.br2].entry(lt.br1).or_insert((0.0, 0.0));
            entries[lt.br2].entry(lt.br2).or_insert((0.0, 0.0));
        }

        // 8b. Reserve structural entries for Touchstone `.sNp` N-port devices and remove their
        //     static DC conductance stamp `dc_g` from `g_base` so `factorize_at(omega)` stamps exact `Y_EM(omega)`.
        for np in &soa.ext.touchstone_nports {
            let n = np.ports.len();
            for p in 0..n {
                let (rp, rn) = np.ports[p];
                for q in 0..n {
                    let (cp, cn) = np.ports[q];
                    let g_dc = np.dc_g[p * n + q];
                    if rp > 0 && cp > 0 {
                        entries[cp - 1].entry(rp - 1).or_insert((0.0, 0.0)).0 -= g_dc;
                    }
                    if rp > 0 && cn > 0 {
                        entries[cn - 1].entry(rp - 1).or_insert((0.0, 0.0)).0 += g_dc;
                    }
                    if rn > 0 && cp > 0 {
                        entries[cp - 1].entry(rn - 1).or_insert((0.0, 0.0)).0 += g_dc;
                    }
                    if rn > 0 && cn > 0 {
                        entries[cn - 1].entry(rn - 1).or_insert((0.0, 0.0)).0 -= g_dc;
                    }
                }
            }
        }

        // 8c. Stamp RF port Thevenin termination `-Z0` onto `(br, br)` (`V+ - V- - Z0 * I_src = V_th`).
        for &(br, z0) in rf_ports {
            // Replace any bias termination with the exact reference impedance.
            entries[br].entry(br).or_insert((0.0, 0.0)).0 = -z0.re;
        }

        // Flatten BTreeMap columns into sorted CSC arrays.
        let mut col_ptr = Vec::with_capacity(dim + 1);
        let mut row_idx = Vec::new();
        let mut g_base = Vec::new();
        let mut c_base = Vec::new();
        col_ptr.push(0);
        for col_map in &entries {
            for (&r, &(g, c)) in col_map {
                row_idx.push(r);
                g_base.push(g);
                c_base.push(c);
            }
            col_ptr.push(row_idx.len());
        }
        let nnz = row_idx.len();

        let find_slot = |row: usize, col: usize| -> usize {
            let slice = &row_idx[col_ptr[col]..col_ptr[col + 1]];
            let off = slice
                .binary_search(&row)
                .expect("transmission-line AC slot was reserved");
            col_ptr[col] + off
        };

        let port_reactances = rf_ports
            .iter()
            .filter(|(_, z)| z.im != 0.0)
            .map(|&(br, z)| (find_slot(br, br), z.im))
            .collect();
        let mut tline_slots = Vec::with_capacity(soa.ext.tlines.len());
        for tl in &soa.ext.tlines {
            let mut eq1_v2 = Vec::new();
            let mut eq2_v2 = Vec::new();
            if tl.p2_pos > 0 {
                eq1_v2.push((find_slot(tl.br1, tl.p2_pos - 1), 1.0));
                eq2_v2.push((find_slot(tl.br2, tl.p2_pos - 1), 1.0));
            }
            if tl.p2_neg > 0 {
                eq1_v2.push((find_slot(tl.br1, tl.p2_neg - 1), -1.0));
                eq2_v2.push((find_slot(tl.br2, tl.p2_neg - 1), -1.0));
            }
            tline_slots.push(TlineAcSlots {
                z0: tl.z0,
                td: tl.td,
                eq1_v2,
                eq1_i2: find_slot(tl.br1, tl.br2),
                eq2_v2,
                eq2_i2: find_slot(tl.br2, tl.br2),
            });
        }

        let mut ltra_slots = Vec::with_capacity(soa.ext.ltra.len());
        for lt in &soa.ext.ltra {
            let mut eq1_v2 = Vec::new();
            let mut eq2_v2 = Vec::new();
            if lt.p2_pos > 0 {
                eq1_v2.push((find_slot(lt.br1, lt.p2_pos - 1), 1.0));
                eq2_v2.push((find_slot(lt.br2, lt.p2_pos - 1), 1.0));
            }
            if lt.p2_neg > 0 {
                eq1_v2.push((find_slot(lt.br1, lt.p2_neg - 1), -1.0));
                eq2_v2.push((find_slot(lt.br2, lt.p2_neg - 1), -1.0));
            }
            ltra_slots.push(LtraAcSlots {
                r: lt.r,
                l: lt.l,
                c: lt.c,
                g: lt.g,
                len: lt.len,
                eq1_v2,
                eq1_i1: find_slot(lt.br1, lt.br1),
                eq1_i2: find_slot(lt.br1, lt.br2),
                eq2_v2,
                eq2_i1: find_slot(lt.br2, lt.br1),
                eq2_i2: find_slot(lt.br2, lt.br2),
            });
        }

        let mut nport_slots = Vec::with_capacity(soa.ext.touchstone_nports.len());
        for np in &soa.ext.touchstone_nports {
            let n = np.ports.len();
            let mut entry_slots = Vec::with_capacity(n * n);
            for &(rp, rn) in &np.ports {
                for &(cp, cn) in &np.ports {
                    let mut slots = Vec::with_capacity(4);
                    if rp > 0 && cp > 0 {
                        slots.push((find_slot(rp - 1, cp - 1), 1.0));
                    }
                    if rp > 0 && cn > 0 {
                        slots.push((find_slot(rp - 1, cn - 1), -1.0));
                    }
                    if rn > 0 && cp > 0 {
                        slots.push((find_slot(rn - 1, cp - 1), -1.0));
                    }
                    if rn > 0 && cn > 0 {
                        slots.push((find_slot(rn - 1, cn - 1), 1.0));
                    }
                    entry_slots.push(slots);
                }
            }
            nport_slots.push(TouchstoneAcSlots {
                name: np.name.clone(),
                ports: np.ports.clone(),
                network: std::sync::Arc::clone(&np.network),
                entry_slots,
            });
        }

        let sym_ref = SymbolicSparseColMatRef::new_checked(dim, dim, &col_ptr, None, &row_idx);
        let symbolic = factorize_symbolic_lu(sym_ref, LuSymbolicParams::default())
            .map_err(|_| SimError::SingularMatrix { index: 0 })?;

        let lu_req = symbolic
            .factorize_numeric_lu_req::<c64>(Parallelism::None)
            .map_err(|_| SimError::SingularMatrix { index: 0 })?;
        let solve_req = symbolic
            .solve_in_place_req::<c64>(1, Parallelism::None)
            .map_err(|_| SimError::SingularMatrix { index: 0 })?;

        Ok(Self {
            dim,
            col_ptr,
            row_idx,
            g_base,
            c_base,
            values: vec![c64::new(0.0, 0.0); nnz],
            symbolic,
            numeric: NumericLu::new(),
            lu_stack: GlobalPodBuffer::new(lu_req),
            solve_stack: GlobalPodBuffer::new(solve_req),
            rhs_mat: Mat::zeros(dim, 1),
            port_reactances,
            tline_slots,
            ltra_slots,
            nport_slots,
        })
    }

    /// Evaluates $Y(j\omega) = G + j\omega C$ (plus frequency-dependent `T`/`O` stamps) and
    /// computes its numeric complex sparse LU factorization.
    fn stamp_at(&mut self, omega: f64) {
        for i in 0..self.values.len() {
            self.values[i] = c64::new(self.g_base[i], omega * self.c_base[i]);
        }

        for &(slot, x) in &self.port_reactances {
            self.values[slot].im -= x;
        }

        // Stamp lossless transmission-line frequency-domain ABCD equations
        for tl in &self.tline_slots {
            let theta = omega * tl.td;
            let cos_t = c64::new(theta.cos(), 0.0);
            let j_sin_t = c64::new(0.0, theta.sin());
            let neg_cos = c64::new(-theta.cos(), 0.0);
            let z_sin = j_sin_t * c64::new(tl.z0, 0.0);
            let neg_y_sin = c64::new(0.0, -theta.sin() / tl.z0);
            for &(slot, sgn) in &tl.eq1_v2 {
                self.values[slot] += neg_cos * c64::new(sgn, 0.0);
            }
            self.values[tl.eq1_i2] = z_sin;
            for &(slot, sgn) in &tl.eq2_v2 {
                self.values[slot] += neg_y_sin * c64::new(sgn, 0.0);
            }
            self.values[tl.eq2_i2] = cos_t;
        }

        // Stamp lossy LTRA frequency-domain ABCD equations:
        // gamma = sqrt((R + j*w*L) * (G + j*w*C)), Zc = sqrt((R + j*w*L) / (G + j*w*C))
        for lt in &self.ltra_slots {
            let z_ser = c64::new(lt.r, omega * lt.l);
            let y_sh = c64::new(lt.g, omega * lt.c);
            let gamma_l = c64_sqrt(z_ser * y_sh) * c64::new(lt.len, 0.0);
            let (cosh_gl, sinh_gl) = c64_cosh_sinh(gamma_l);
            // Zc*sinh(gamma*l) = Z*l*sinhc(gamma*l), including the
            // finite DC limit when either series or shunt term vanishes.
            let sinhc = if gamma_l.re == 0.0 && gamma_l.im == 0.0 {
                c64::new(1.0, 0.0)
            } else {
                sinh_gl / gamma_l
            };
            let length = c64::new(lt.len, 0.0) * sinhc;
            for &(slot, sgn) in &lt.eq1_v2 {
                self.values[slot] += c64::new(-sgn, 0.0) * cosh_gl;
            }
            self.values[lt.eq1_i1] = c64::new(0.0, 0.0);
            self.values[lt.eq1_i2] = z_ser * length;
            for &(slot, sgn) in &lt.eq2_v2 {
                self.values[slot] += c64::new(-sgn, 0.0) * y_sh * length;
            }
            self.values[lt.eq2_i1] = c64::new(1.0, 0.0);
            self.values[lt.eq2_i2] = cosh_gl;
        }

        // Stamp frequency-dependent linear Touchstone `.sNp` admittance matrices `Y_EM(f)`
        let freq_hz = omega / (2.0 * std::f64::consts::PI);
        for np in &self.nport_slots {
            let y_mat = np.network.eval_y(freq_hz);
            for (k, &(yr, yi)) in y_mat.iter().enumerate() {
                let yv = c64::new(yr, yi);
                for &(slot, sgn) in &np.entry_slots[k] {
                    self.values[slot] += yv * c64::new(sgn, 0.0);
                }
            }
        }
    }

    /// The DC conductance is retained from the bias matrix. At nonzero
    /// harmonics apply the same ABCD and EM interpolation as AC and SP.
    pub(crate) fn harmonic(
        &mut self,
        omega: f64,
        ports: &[(usize, num_complex::Complex64)],
    ) -> Vec<(usize, usize, num_complex::Complex64)> {
        self.stamp_at(omega);
        for &(br, z) in ports {
            let range = self.col_ptr[br]..self.col_ptr[br + 1];
            for i in range {
                if self.row_idx[i] == br {
                    self.values[i] = c64::new(-z.re, -z.im);
                }
            }
        }
        let mut out = Vec::new();
        for col in 0..self.dim {
            for i in self.col_ptr[col]..self.col_ptr[col + 1] {
                let z = self.values[i];
                if z.re != 0.0 || z.im != 0.0 {
                    out.push((
                        self.row_idx[i],
                        col,
                        num_complex::Complex64::new(z.re, z.im),
                    ));
                }
            }
        }
        out
    }

    fn factorize_at(&mut self, omega: f64) -> SimResult<()> {
        self.stamp_at(omega);
        let sym_ref = SymbolicSparseColMatRef::new_checked(
            self.dim,
            self.dim,
            &self.col_ptr,
            None,
            &self.row_idx,
        );
        let mat_ref = SparseColMatRef::new(sym_ref, self.values.as_slice());

        self.symbolic
            .factorize_numeric_lu(
                &mut self.numeric,
                mat_ref,
                Parallelism::None,
                PodStack::new(&mut self.lu_stack),
            )
            .map(|_| ())
            .map_err(|_| SimError::SingularMatrix { index: 0 })
    }

    fn solve_forward(&mut self, rhs: &[c64], out: &mut [(f64, f64)]) -> SimResult<()> {
        for (i, &b) in rhs.iter().enumerate().take(self.dim) {
            self.rhs_mat[(i, 0)] = b;
        }
        // SAFETY: `self.numeric` was just populated by `self.factorize_at`.
        let factor = unsafe { LuRef::new_unchecked(&self.symbolic, &self.numeric) };
        factor.solve_in_place_with_conj(
            faer::Conj::No,
            self.rhs_mat.as_mut(),
            Parallelism::None,
            PodStack::new(&mut self.solve_stack),
        );
        for (i, slot) in out.iter_mut().enumerate().take(self.dim) {
            let v = self.rhs_mat[(i, 0)];
            if !v.re.is_finite() || !v.im.is_finite() {
                return Err(SimError::SingularMatrix { index: i });
            }
            *slot = (v.re, v.im);
        }
        Ok(())
    }

    fn solve_transpose(&mut self, rhs: &[c64], out: &mut [c64]) -> SimResult<()> {
        for (i, &b) in rhs.iter().enumerate().take(self.dim) {
            self.rhs_mat[(i, 0)] = b;
        }
        // SAFETY: `self.numeric` was just populated by `self.factorize_at`.
        let factor = unsafe { LuRef::new_unchecked(&self.symbolic, &self.numeric) };
        factor.solve_transpose_in_place_with_conj(
            faer::Conj::No,
            self.rhs_mat.as_mut(),
            Parallelism::None,
            PodStack::new(&mut self.solve_stack),
        );
        for (i, slot) in out.iter_mut().enumerate().take(self.dim) {
            let v = self.rhs_mat[(i, 0)];
            if !v.re.is_finite() || !v.im.is_finite() {
                return Err(SimError::SingularMatrix { index: i });
            }
            *slot = v;
        }
        Ok(())
    }
}

#[inline]
fn c64_sqrt(z: c64) -> c64 {
    let r = z.re.hypot(z.im);
    let a = (0.5 * (r + z.re.abs())).sqrt();
    if a == 0.0 {
        c64::new(0.0, 0.0)
    } else if z.re >= 0.0 {
        c64::new(a, z.im / (2.0 * a))
    } else {
        c64::new(z.im.abs() / (2.0 * a), a.copysign(z.im))
    }
}

#[inline]
fn c64_cosh_sinh(z: c64) -> (c64, c64) {
    // cosh(a + jb) = cosh(a)cos(b) + j sinh(a)sin(b)
    // sinh(a + jb) = sinh(a)cos(b) + j cosh(a)sin(b)
    let a = z.re.clamp(-300.0, 300.0);
    let b = z.im;
    let ca = a.cosh();
    let sa = a.sinh();
    let (sb, cb) = b.sin_cos();
    (c64::new(ca * cb, sa * sb), c64::new(sa * cb, ca * sb))
}

/// Runs a small-signal `.ac` frequency sweep starting from the DC operating point.
#[allow(clippy::too_many_arguments)]
pub fn solve_ac_sweep(
    topology: &mut CompiledTopology,
    backend: &dyn ComputeBackend,
    linear_solver: &mut AdaptiveSparseSolver,
    nonlinear_solver: &mut NonlinearSolver,
    sweep: AcSweepType,
    points: usize,
    fstart: f64,
    fstop: f64,
) -> SimResult<AcResult> {
    let freqs = build_frequency_grid(
        sweep,
        points,
        fstart,
        fstop,
        nonlinear_solver.limits.max_points,
    )?;

    // 1. Solve DC operating point to linearize all nonlinear devices in `topology.jacobian`.
    let op = nonlinear_solver.solve_dc_op(topology, backend, linear_solver)?;

    // 2. Build the AC excitation RHS from `AC <mag> <phase>` attributes on V and I sources.
    let dim = topology.soa.mna_dim;
    let mut rhs_ac = vec![c64::new(0.0, 0.0); dim];
    for i in 0..topology.soa.vsrc_names.len() {
        let mag = topology.soa.vsrc_ac_mag.get(i).copied().unwrap_or(0.0);
        if mag != 0.0 {
            let ph = topology
                .soa
                .vsrc_ac_phase_deg
                .get(i)
                .copied()
                .unwrap_or(0.0)
                .to_radians();
            let (s, c) = ph.sin_cos();
            rhs_ac[topology.soa.vsrc_branch_idx[i]] += c64::new(mag * c, mag * s);
        }
    }
    for i in 0..topology.soa.isrc_names.len() {
        let mag = topology.soa.isrc_ac_mag.get(i).copied().unwrap_or(0.0);
        if mag != 0.0 {
            let ph = topology
                .soa
                .isrc_ac_phase_deg
                .get(i)
                .copied()
                .unwrap_or(0.0)
                .to_radians();
            let (s, c) = ph.sin_cos();
            let phasor = c64::new(mag * c, mag * s);
            let p = topology.soa.isrc_n_pos[i];
            let n = topology.soa.isrc_n_neg[i];
            if p > 0 {
                rhs_ac[p - 1] -= phasor;
            }
            if n > 0 {
                rhs_ac[n - 1] += phasor;
            }
        }
    }

    // 3. Assemble `G ∪ C` once and sweep all frequencies.
    let soa = &topology.soa;
    let ports = if soa
        .vsrc_waveforms
        .iter()
        .any(|w| matches!(w, rustspice_core::SourceWaveform::Rf { .. }))
    {
        (0..soa.vsrc_names.len())
            .filter(|&i| soa.vsrc_portnum[i].is_some())
            .map(|i| {
                (
                    soa.vsrc_branch_idx[i],
                    c64::new(soa.vsrc_z0[i], soa.vsrc_z0_imag[i]),
                )
            })
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let mut sys = ComplexAcSystem::assemble_with_ports(topology, &op.solution, &ports)?;
    let mut solutions = Vec::with_capacity(freqs.len());
    for &f in &freqs {
        let omega = 2.0 * std::f64::consts::PI * f;
        sys.factorize_at(omega)?;
        let mut x_f = vec![(0.0, 0.0); dim];
        for (i, w) in topology.soa.vsrc_waveforms.iter().enumerate() {
            if let rustspice_core::SourceWaveform::Rf { tones, .. } = w {
                let t = tones
                    .iter()
                    .find(|t| (t.freq - f).abs() < 1e-10 * f)
                    .unwrap_or(&tones[0]);
                let (s, c) = t.phase.to_radians().sin_cos();
                rhs_ac[topology.soa.vsrc_branch_idx[i]] = c64::new(c * t.peak, s * t.peak);
            }
        }
        sys.solve_forward(&rhs_ac, &mut x_f)?;
        solutions.push(x_f);
    }

    Ok(AcResult {
        frequencies: freqs,
        solutions,
    })
}

/// Runs a small-signal `.noise` spectral density and integrated RMS noise analysis.
#[allow(clippy::too_many_arguments)]
pub fn solve_noise_analysis(
    topology: &mut CompiledTopology,
    backend: &dyn ComputeBackend,
    linear_solver: &mut AdaptiveSparseSolver,
    nonlinear_solver: &mut NonlinearSolver,
    out_pos: usize,
    out_neg: usize,
    input_src: &str,
    sweep: AcSweepType,
    points: usize,
    fstart: f64,
    fstop: f64,
    temp_kelvin: f64,
) -> SimResult<NoiseResult> {
    let freqs = build_frequency_grid(
        sweep,
        points,
        fstart,
        fstop,
        nonlinear_solver.limits.max_points,
    )?;

    // 1. Solve DC operating point.
    let op = nonlinear_solver.solve_dc_op(topology, backend, linear_solver)?;
    let dim = topology.soa.mna_dim;

    // 2. Build unit stimulus RHS for `input_src` (to compute input-referred noise gain |H_in(jω)|).
    let mut rhs_in = vec![c64::new(0.0, 0.0); dim];
    let mut found_src = false;
    for i in 0..topology.soa.vsrc_names.len() {
        if topology.soa.vsrc_names[i].eq_ignore_ascii_case(input_src) {
            rhs_in[topology.soa.vsrc_branch_idx[i]] = c64::new(1.0, 0.0);
            found_src = true;
            break;
        }
    }
    if !found_src {
        for i in 0..topology.soa.isrc_names.len() {
            if topology.soa.isrc_names[i].eq_ignore_ascii_case(input_src) {
                let p = topology.soa.isrc_n_pos[i];
                let n = topology.soa.isrc_n_neg[i];
                if p > 0 {
                    rhs_in[p - 1] = c64::new(-1.0, 0.0);
                }
                if n > 0 {
                    rhs_in[n - 1] = c64::new(1.0, 0.0);
                }
                found_src = true;
                break;
            }
        }
    }
    if !found_src {
        return Err(SimError::TopologyError(format!(
            "`.noise`: input reference source `{input_src}` is not an independent V or I source"
        )));
    }

    // Adjoint output selector: e_{out+} - e_{out-}
    let mut rhs_adj = vec![c64::new(0.0, 0.0); dim];
    if out_pos > 0 && out_pos <= dim {
        rhs_adj[out_pos - 1] += c64::new(1.0, 0.0);
    }
    if out_neg > 0 && out_neg <= dim {
        rhs_adj[out_neg - 1] -= c64::new(1.0, 0.0);
    }

    // 3. Assemble unified complex matrix once and precompute frequency-independent white noise sources:
    //    `(node_p, node_n, S_i_white)` in A^2/Hz.
    let mut sys = ComplexAcSystem::assemble(topology, &op.solution)?;
    let white_sources = collect_white_noise_sources(&topology.soa, &op.solution, temp_kelvin);

    let mut onoise_spectrum = Vec::with_capacity(freqs.len());
    let mut inoise_spectrum = Vec::with_capacity(freqs.len());
    let mut x_gain = vec![(0.0, 0.0); dim];
    let mut lambda = vec![c64::new(0.0, 0.0); dim];

    let transfer_sq = |lam: &[c64], p: usize, n: usize| -> f64 {
        let lp = if p > 0 {
            lam[p - 1]
        } else {
            c64::new(0.0, 0.0)
        };
        let ln = if n > 0 {
            lam[n - 1]
        } else {
            c64::new(0.0, 0.0)
        };
        let d = lp - ln;
        d.re * d.re + d.im * d.im
    };

    for &f in &freqs {
        let omega = 2.0 * std::f64::consts::PI * f;
        sys.factorize_at(omega)?;

        // Forward solve for transfer gain H_in(jω) = V_out / U_in
        sys.solve_forward(&rhs_in, &mut x_gain)?;
        let vp = if out_pos > 0 {
            x_gain[out_pos - 1]
        } else {
            (0.0, 0.0)
        };
        let vn = if out_neg > 0 {
            x_gain[out_neg - 1]
        } else {
            (0.0, 0.0)
        };
        let gain_mag = (vp.0 - vn.0).hypot(vp.1 - vn.1);

        // Single transposed solve for adjoint noise transfer functions across ALL devices!
        sys.solve_transpose(&rhs_adj, &mut lambda)?;

        let mut s_v_out = 0.0_f64;
        for &(p, n, s_i) in &white_sources {
            s_v_out += transfer_sq(&lambda, p, n) * s_i;
        }
        // OSDI frequency-dependent noise sources (thermal + shot + 1/f flicker)
        for dev in &mut topology.soa.ext.osdi {
            for (p, n, s_i) in dev.eval_noise(&op.solution, f)? {
                s_v_out += transfer_sq(&lambda, p, n)
                    * s_i
                    * noise_weight(&topology.soa.parallel_weights, &dev.name);
            }
        }

        let onoise = s_v_out.max(0.0).sqrt();
        let inoise = if gain_mag > 1e-30 {
            onoise / gain_mag
        } else {
            0.0
        };
        onoise_spectrum.push(onoise);
        inoise_spectrum.push(inoise);
    }

    let onoise_total = integrate_noise_spectrum(&freqs, &onoise_spectrum);
    let inoise_total = integrate_noise_spectrum(&freqs, &inoise_spectrum);

    Ok(NoiseResult {
        frequencies: freqs,
        onoise_spectrum,
        inoise_spectrum,
        onoise_total,
        inoise_total,
    })
}

/// Runs a multi-port small-signal S-parameter (`.sp`), Rollett stability ($K$, $B_{1f}$, MAG/MSG),
/// exact adjoint RF Noise Figure ($\text{NF}$, $\text{NF}_{\min}$, $R_n$, $\Gamma_{\text{opt}}$),
/// and optional frequency-domain circuit adjoint ($\partial S / \partial Y_{\text{EM}}$) analysis.
#[allow(clippy::too_many_arguments)]
pub fn solve_sp_analysis(
    topology: &mut CompiledTopology,
    backend: &dyn ComputeBackend,
    linear_solver: &mut AdaptiveSparseSolver,
    nonlinear_solver: &mut NonlinearSolver,
    sweep: AcSweepType,
    points: usize,
    fstart: f64,
    fstop: f64,
    donoise: bool,
    compute_em_adjoint: bool,
    temp_kelvin: f64,
) -> SimResult<SpResult> {
    solve_sp_metrics(
        topology,
        backend,
        linear_solver,
        nonlinear_solver,
        sweep,
        points,
        fstart,
        fstop,
        donoise,
        compute_em_adjoint,
        temp_kelvin,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn solve_sp_metrics(
    topology: &mut CompiledTopology,
    backend: &dyn ComputeBackend,
    linear_solver: &mut AdaptiveSparseSolver,
    nonlinear_solver: &mut NonlinearSolver,
    sweep: AcSweepType,
    points: usize,
    fstart: f64,
    fstop: f64,
    donoise: bool,
    compute_em_adjoint: bool,
    temp_kelvin: f64,
    requested: Option<(&rustspice_core::Netlist, &[Param])>,
) -> SimResult<SpResult> {
    let freqs = build_frequency_grid(
        sweep,
        points,
        fstart,
        fstop,
        nonlinear_solver.limits.max_points,
    )?;

    // 1. Discover RF ports sorted by 1-based `portnum`.
    let mut rf_ports: Vec<(usize, usize, usize, usize, c64)> = Vec::new();
    for i in 0..topology.soa.vsrc_names.len() {
        if let Some(pnum) = topology.soa.vsrc_portnum.get(i).copied().flatten() {
            let z0 = topology.soa.vsrc_z0[i];
            rf_ports.push((
                pnum,
                topology.soa.vsrc_n_pos[i],
                topology.soa.vsrc_n_neg[i],
                topology.soa.vsrc_branch_idx[i],
                c64::new(
                    z0,
                    topology
                        .soa
                        .vsrc_z0_imag
                        .get(i)
                        .copied()
                        .unwrap_or_default(),
                ),
            ));
        }
    }
    rf_ports.sort_by_key(|&(pnum, _, _, _, _)| pnum);
    let n_ports = rf_ports.len();
    if n_ports == 0 {
        return Err(SimError::TopologyError(
            "`.sp` analysis requires at least one RF port (`V... portnum 1 z0 50` or `P1 ...`)"
                .to_string(),
        ));
    }

    // A lossless line is a short at DC. Two ideal port voltage sources then
    // form a singular loop before reaching the AC stamps. Terminate those
    // ports for the bias solve, restoring the ordinary source cards even on error.
    let soa = &mut topology.soa;
    for &(idx, r) in &soa.rf_bias_stamps {
        soa.cond_buf[idx] = r;
    }
    let bias = nonlinear_solver.solve_dc_op(topology, backend, linear_solver);
    for &(idx, _) in &topology.soa.rf_bias_stamps {
        topology.soa.cond_buf[idx] = 0.0;
    }
    let op = bias?;
    let dim = topology.soa.mna_dim;

    // 3. Assemble complex MNA system with RF port Thevenin impedances `V+ - V- - Z0 * I_src = V_th`.
    let port_terms: Vec<(usize, c64)> =
        rf_ports.iter().map(|&(_, _, _, br, z0)| (br, z0)).collect();
    let mut sys = ComplexAcSystem::assemble_with_ports(topology, &op.solution, &port_terms)?;

    let z0_ohm: Vec<f64> = rf_ports.iter().map(|port| port.4.re).collect();
    let z0_imag_ohm = if rf_ports.iter().any(|port| port.4.im != 0.0) {
        rf_ports.iter().map(|port| port.4.im).collect()
    } else {
        Vec::new()
    };
    let need_noise = donoise && n_ports == 2;
    let need_adjoints = need_noise || compute_em_adjoint;
    let mut metric_adjoints = compute_em_adjoint.then(SpMetricAdjoints::default);
    let mut directions = if let Some((net, params)) = requested {
        metrics::prepare(
            net,
            params,
            topology,
            backend,
            linear_solver,
            &op.solution,
            need_noise,
        )?
    } else {
        Vec::new()
    };

    let white_sources = if need_noise {
        collect_white_noise_sources(&topology.soa, &op.solution, temp_kelvin)
    } else {
        Vec::new()
    };

    // Prebuild forward RHS vectors (unit incident wave `a_p = 1` -> `V_th,p = 2 * sqrt(Re(Z0_p))`)
    // and outgoing-wave adjoint selector vectors `c_q` (`b_q = (V_q+ - V_q- + conj(Z0_q) * I_src_q) / (2 * sqrt(Re(Z0_q)))`).
    let mut rhs_fwd: Vec<Vec<c64>> = Vec::with_capacity(n_ports);
    let mut rhs_adj: Vec<Vec<c64>> = Vec::with_capacity(n_ports);
    for &(_, np, nn, br, z0) in &rf_ports {
        let mut rf = vec![c64::new(0.0, 0.0); dim];
        let sq = z0.re.sqrt();
        rf[br] = c64::new(2.0 * sq, 0.0);
        rhs_fwd.push(rf);

        let mut ra = vec![c64::new(0.0, 0.0); dim];
        let inv_2sq = 0.5 / sq;
        if np > 0 {
            ra[np - 1] += c64::new(inv_2sq, 0.0);
        }
        if nn > 0 {
            ra[nn - 1] -= c64::new(inv_2sq, 0.0);
        }
        ra[br] += c64::new(0.5 * sq, -z0.im * inv_2sq);
        rhs_adj.push(ra);
    }

    let mut s_matrices = Vec::with_capacity(freqs.len());
    let mut rollett_k = Vec::new();
    let mut b1f_vec = Vec::new();
    let mut mag_msg_db = Vec::new();
    let mut nf_db = Vec::new();
    let mut nf_min_db = Vec::new();
    let mut rn_ohm = Vec::new();
    let mut gamma_opt = Vec::new();
    let mut em_adjoints = Vec::new();

    let mut x_fwd: Vec<Vec<(f64, f64)>> = vec![vec![(0.0, 0.0); dim]; n_ports];
    let mut lam_adj: Vec<Vec<c64>> = vec![vec![c64::new(0.0, 0.0); dim]; n_ports];

    let node_diff_x = |x: &[(f64, f64)], p: usize, n: usize| -> c64 {
        let vp = if p > 0 { x[p - 1] } else { (0.0, 0.0) };
        let vn = if n > 0 { x[n - 1] } else { (0.0, 0.0) };
        c64::new(vp.0 - vn.0, vp.1 - vn.1)
    };
    let node_diff_lam = |lam: &[c64], p: usize, n: usize| -> c64 {
        let lp = if p > 0 {
            lam[p - 1]
        } else {
            c64::new(0.0, 0.0)
        };
        let ln = if n > 0 {
            lam[n - 1]
        } else {
            c64::new(0.0, 0.0)
        };
        lp - ln
    };

    for &f in &freqs {
        let omega = 2.0 * std::f64::consts::PI * f;
        sys.factorize_at(omega)?;

        // Forward triangular solves: column `p` of `S(omega)` from `a_p = 1`.
        let mut s_mat = vec![(0.0_f64, 0.0_f64); n_ports * n_ports];
        for p in 0..n_ports {
            sys.solve_forward(&rhs_fwd[p], &mut x_fwd[p])?;
            for q in 0..n_ports {
                let (_, np, nn, br, z0) = rf_ports[q];
                let sq = z0.re.sqrt();
                let vq = node_diff_x(&x_fwd[p], np, nn);
                let iq = c64::new(x_fwd[p][br].0, x_fwd[p][br].1);
                let bq = (vq + iq * c64::new(z0.re, -z0.im)) * c64::new(0.5 / sq, 0.0);
                s_mat[q * n_ports + p] = (bq.re, bq.im);
            }
        }

        let mut noise = None;
        // Adjoint transpose solves (shared for BOTH RF Noise Figure AND exact `dS/dY_EM`!).
        if need_adjoints {
            for q in 0..n_ports {
                sys.solve_transpose(&rhs_adj[q], &mut lam_adj[q])?;
            }
        }

        if n_ports == 2 {
            let s11 = c64::new(s_mat[0].0, s_mat[0].1);
            let s12 = c64::new(s_mat[1].0, s_mat[1].1);
            let s21 = c64::new(s_mat[2].0, s_mat[2].1);
            let s22 = c64::new(s_mat[3].0, s_mat[3].1);
            let delta = s11 * s22 - s12 * s21;
            let s11_sq = s11.re * s11.re + s11.im * s11.im;
            let s22_sq = s22.re * s22.re + s22.im * s22.im;
            let del_sq = delta.re * delta.re + delta.im * delta.im;
            let s12_mag = s12.re.hypot(s12.im);
            let s21_mag = s21.re.hypot(s21.im);
            let denom = 2.0 * s12_mag * s21_mag;
            let k_val = if denom > 1e-30 {
                (1.0 - s11_sq - s22_sq + del_sq) / denom
            } else {
                f64::INFINITY
            };
            let b1f_val = 1.0 + s11_sq - s22_sq - del_sq;
            let gain_lin = if s12_mag > 1e-30 {
                let msg = s21_mag / s12_mag;
                if k_val >= 1.0 && k_val.is_finite() {
                    msg * (k_val - (k_val * k_val - 1.0).max(0.0).sqrt())
                } else {
                    msg
                }
            } else {
                s21_mag * s21_mag
            };
            rollett_k.push(k_val);
            b1f_vec.push(b1f_val);
            mag_msg_db.push(10.0 * gain_lin.max(1e-30).log10());

            if need_noise {
                // Accumulate exact 2x2 normalized outgoing noise wave correlation matrix
                // `C_S[i,j] = <b_{n,i} b_{n,j}^*> / (k_B * T_0)` via adjoint transfer functions!
                let mut c11 = 0.0_f64;
                let mut c22 = 0.0_f64;
                let mut c12 = c64::new(0.0, 0.0);
                let inv_kt0 = 1.0 / (K_BOLTZMANN * T0_NOISE_K);

                let mut noise_rhs = compute_em_adjoint.then(|| vec![c64::new(0., 0.); dim]);
                let mut accum_uncorr = |p: usize, n: usize, s_i: f64| {
                    let d1 = node_diff_lam(&lam_adj[0], p, n);
                    let d2 = node_diff_lam(&lam_adj[1], p, n);
                    let w = s_i * inv_kt0;
                    if let Some(rhs) = &mut noise_rhs {
                        metrics::inject(rhs, (p, n), d2, w);
                    }
                    c11 += (d1.re * d1.re + d1.im * d1.im) * w;
                    c22 += (d2.re * d2.re + d2.im * d2.im) * w;
                    // d1 * conj(d2)
                    c12 += c64::new(d1.re * d2.re + d1.im * d2.im, d1.im * d2.re - d1.re * d2.im)
                        * c64::new(w, 0.0);
                };

                for &(p, n, s_i) in &white_sources {
                    accum_uncorr(p, n, s_i);
                }
                for dev in &mut topology.soa.ext.osdi {
                    for (p, n, s_i) in dev.eval_noise(&op.solution, f)? {
                        accum_uncorr(
                            p,
                            n,
                            s_i * noise_weight(&topology.soa.parallel_weights, &dev.name),
                        );
                    }
                }
                // Nyquist-Twiss thermal noise of passive Touchstone `.sNp` networks:
                // `C_I = 4 k_B T_circuit * Re(Y_EM(omega))` -> `lam_i^T * C_I * conj(lam_j)`.
                let four_kt_norm = 4.0 * (temp_kelvin / T0_NOISE_K);
                for np in &sys.nport_slots {
                    let m = np.ports.len();
                    let y_mat = np.network.eval_y(f);
                    let mut d1_v = Vec::with_capacity(m);
                    let mut d2_v = Vec::with_capacity(m);
                    for &(pp, pn) in &np.ports {
                        d1_v.push(node_diff_lam(&lam_adj[0], pp, pn));
                        d2_v.push(node_diff_lam(&lam_adj[1], pp, pn));
                    }
                    for a in 0..m {
                        for b in 0..m {
                            let g_ab = 0.5 * (y_mat[a * m + b].0 + y_mat[b * m + a].0);
                            if g_ab == 0.0 {
                                continue;
                            }
                            let w = four_kt_norm
                                * g_ab
                                * noise_weight(&topology.soa.parallel_weights, &np.name);
                            let d1a = d1_v[a];
                            let d1b = d1_v[b];
                            let d2a = d2_v[a];
                            let d2b = d2_v[b];
                            if let Some(rhs) = &mut noise_rhs {
                                metrics::inject(rhs, np.ports[a], d2b, w);
                            }
                            c11 += (d1a.re * d1b.re + d1a.im * d1b.im) * w;
                            c22 += (d2a.re * d2b.re + d2a.im * d2b.im) * w;
                            c12 += c64::new(
                                d1a.re * d2b.re + d1a.im * d2b.im,
                                d1a.im * d2b.re - d1a.re * d2b.im,
                            ) * c64::new(w, 0.0);
                        }
                    }
                }

                if let Some(rhs) = noise_rhs {
                    let mut transfer = vec![(0., 0.); dim];
                    sys.solve_forward(&rhs, &mut transfer)?;
                    noise = Some((c22, transfer));
                }
                // Exact closed-form wave-correlation noise parameters (Wedge & Rutledge 1992):
                let s21_sq = (s21_mag * s21_mag).max(1e-30);
                let f_50 = (1.0 + c22 / s21_sq).max(1.0);
                let alpha = c22;
                let s11_conj = c64::new(s11.re, -s11.im);
                let cross = c12 * s21 * s11_conj;
                let beta = (c11 * s21_sq + c22 * s11_sq - 2.0 * cross.re).max(0.0);
                let gamma = c12 * s21 - c64::new(c22, 0.0) * s11;
                let g_mag = gamma.re.hypot(gamma.im);
                let (f_min, g_opt) = if g_mag > 1e-30 && (alpha + beta) > 2.0 * g_mag {
                    let eta = (alpha + beta) / (2.0 * g_mag);
                    let r_opt = (eta - (eta * eta - 1.0).max(0.0).sqrt()).clamp(0.0, 0.999_999);
                    let f_m = 1.0
                        + ((alpha + beta * r_opt * r_opt - 2.0 * g_mag * r_opt)
                            / (s21_sq * (1.0 - r_opt * r_opt)))
                            .max(0.0);
                    let g_opt_c = c64::new(-r_opt * gamma.re / g_mag, r_opt * gamma.im / g_mag);
                    (f_m.min(f_50), (g_opt_c.re, g_opt_c.im))
                } else {
                    (f_50, (0.0, 0.0))
                };
                let rn = (z0_ohm[0] / (4.0 * s21_sq)) * (alpha + beta - 2.0 * gamma.re).max(0.0);
                nf_db.push(10.0 * f_50.log10());
                nf_min_db.push(10.0 * f_min.max(1.0).log10());
                rn_ohm.push(rn);
                gamma_opt.push(g_opt);
            }
        }

        // Exact frequency-domain circuit adjoint w.r.t. every Touchstone EM block `Y_EM(omega)`:
        // `dS_{q,p} / dY_EM[a,b] = -(lam_q[a+] - lam_q[a-]) * (x_p[b+] - x_p[b-])`
        if compute_em_adjoint && !sys.nport_slots.is_empty() {
            let mut per_block = Vec::with_capacity(sys.nport_slots.len());
            for np in &sys.nport_slots {
                let m = np.ports.len();
                let mut ds_dy = Vec::with_capacity(n_ports * n_ports);
                for lam_q in &lam_adj {
                    let mut lam_p = Vec::with_capacity(m);
                    for &(ap, an) in &np.ports {
                        lam_p.push(node_diff_lam(lam_q, ap, an));
                    }
                    for x_p_vec in &x_fwd {
                        let mut x_p = Vec::with_capacity(m);
                        for &(bp, bn) in &np.ports {
                            x_p.push(node_diff_x(x_p_vec, bp, bn));
                        }
                        let mut mat = Vec::with_capacity(m * m);
                        for &la in &lam_p {
                            for &xb in &x_p {
                                let d = -(la * xb);
                                mat.push((d.re, d.im));
                            }
                        }
                        ds_dy.push(mat);
                    }
                }
                per_block.push(NPortSAdjoint {
                    name: np.name.clone(),
                    block_ports: m,
                    ds_dy,
                });
            }
            em_adjoints.push(per_block);
        }

        if let Some(adj) = &mut metric_adjoints {
            let em = em_adjoints.last().map(Vec::as_slice).unwrap_or_default();
            adj.frequencies.push(metrics::frequency(
                &topology.soa,
                &rf_ports,
                &x_fwd,
                &lam_adj,
                &s_mat,
                em,
                f,
                temp_kelvin,
                noise,
                &mut directions,
                requested.map(|r| r.0),
                rollett_k.last().copied(),
                mag_msg_db.last().copied(),
                nf_db.last().copied(),
            )?);
        }
        s_matrices.push(s_mat);
    }

    Ok(SpResult {
        frequencies: freqs,
        num_ports: n_ports,
        z0_ohm,
        z0_imag_ohm,
        mixed_mode: None,
        s_matrices,
        rollett_k,
        b1f: b1f_vec,
        mag_msg_db,
        nf_db,
        nf_min_db,
        rn_ohm,
        gamma_opt,
        em_adjoints,
        metric_adjoints,
    })
}

// A representative cell's external current transfer already contains m.
// Independent parallel noise powers add as m, so divide the internal PSD
// by m before applying the squared transfer. Include split series elements.
fn noise_weight(weights: &std::collections::BTreeMap<String, f64>, name: &str) -> f64 {
    weights
        .get(name)
        .or_else(|| {
            name.rsplit_once('#')
                .and_then(|(base, _)| weights.get(base))
        })
        .copied()
        .unwrap_or(1.0)
        .recip()
}

/// Collects frequency-independent thermal & shot current-noise PSDs `(node_p, node_n, A^2/Hz)`
/// at the converged DC operating point `x_op`.
fn collect_white_noise_sources(
    soa: &DeviceSoaBuffer,
    x_op: &[f64],
    temp_kelvin: f64,
) -> Vec<(usize, usize, f64)> {
    let weight = |name: &str| noise_weight(&soa.parallel_weights, name);
    let four_kt = 4.0 * K_BOLTZMANN * temp_kelvin;
    let two_q = 2.0 * Q_ELECTRON;
    let mut out = Vec::new();

    // 1. Resistors (including split series resistances `rs`, `rd`, `rb`, `rc`, `re`)
    for i in 0..soa.res_names.len() {
        let g = soa.res_conductance[i];
        if g > 0.0 && g.is_finite() {
            out.push((
                soa.res_n_pos[i],
                soa.res_n_neg[i],
                four_kt * g * weight(&soa.res_names[i]),
            ));
        }
    }

    // 2. Plain diodes: shot noise 2 q |I_d|
    for i in 0..soa.diode_names.len() {
        let id = soa.diode_id[i].abs();
        if id > 0.0 {
            out.push((
                soa.diode_anode[i],
                soa.diode_cathode[i],
                two_q * id * weight(&soa.diode_names[i]),
            ));
        }
    }

    // 3. Extended junctions: shot noise 2 q |I_d|
    let vt = soa.temp_vt;
    for j in &soa.ext.junctions {
        let (id, _, _, _) = j.current(j.voltage(x_op), vt);
        let s = two_q * id.abs() * weight(&j.name);
        if s > 0.0 {
            out.push((j.anode, j.cathode, s));
        }
    }

    // 4. MOSFET channel thermal noise: SPICE3 `4 k T * (2/3) * gm`
    for i in 0..soa.mos_names.len() {
        let gm = soa.mos_gm[i].abs();
        if gm > 0.0 {
            out.push((
                soa.mos_drain[i],
                soa.mos_source[i],
                four_kt * (2.0 / 3.0) * gm * weight(&soa.mos_names[i]),
            ));
        }
    }

    // 5. BJTs: base shot noise 2 q |I_b| + collector shot noise 2 q |I_c|
    for q in &soa.ext.bjts {
        let (ic, ib) = q.dc_currents(x_op, vt);
        if ib.abs() > 0.0 {
            out.push((q.base, q.emitter, two_q * ib.abs() * weight(&q.name)));
        }
        if ic.abs() > 0.0 {
            out.push((q.collector, q.emitter, two_q * ic.abs() * weight(&q.name)));
        }
    }

    // 6. JFETs & MESFETs: channel thermal `4 k T * (2/3) * gm` + gate shot noise
    for f in &soa.ext.fets {
        let (gm, igs, igd) = f.dc_noise_params(x_op, vt);
        if gm.abs() > 0.0 {
            out.push((
                f.drain,
                f.source,
                four_kt * (2.0 / 3.0) * gm.abs() * weight(&f.name),
            ));
        }
        if igs.abs() > 0.0 {
            out.push((f.gate, f.source, two_q * igs.abs() * weight(&f.name)));
        }
        if igd.abs() > 0.0 {
            out.push((f.gate, f.drain, two_q * igd.abs() * weight(&f.name)));
        }
    }

    out
}

/// SPICE3 piecewise power-law (log-log) spectral noise integral:
/// $\sqrt{\int_{f_0}^{f_{N-1}} S_v(f)\,df}$ where `spectrum[i]` is $\sqrt{S_v(f_i)}$.
fn integrate_noise_spectrum(freqs: &[f64], spectrum: &[f64]) -> f64 {
    if freqs.len() < 2 {
        return 0.0;
    }
    let mut total_var = 0.0_f64;
    for i in 0..(freqs.len() - 1) {
        let f1 = freqs[i];
        let f2 = freqs[i + 1];
        if f2 <= f1 || f1 <= 0.0 {
            continue;
        }
        let s1 = spectrum[i] * spectrum[i];
        let s2 = spectrum[i + 1] * spectrum[i + 1];
        if s1 <= 0.0 || s2 <= 0.0 {
            total_var += 0.5 * (s1 + s2) * (f2 - f1);
            continue;
        }
        let log_df = (f2 / f1).ln();
        let k = (s2 / s1).ln() / log_df;
        if (k + 1.0).abs() < 1e-6 {
            total_var += s1 * f1 * log_df;
        } else {
            total_var += (s2 * f2 - s1 * f1) / (k + 1.0);
        }
    }
    total_var.max(0.0).sqrt()
}

#[cfg(test)]
mod tests {
    use crate::Simulator;

    #[test]
    fn ac_rc_lowpass_matches_exact_analytic_transfer_function() {
        let deck = r#"RC Low-Pass AC
V1 in 0 DC 1 AC 1
R1 in out 1k
C1 out 0 1n
.ac dec 10 1k 10meg
.end
"#;
        let mut sim = Simulator::from_spice(deck).expect("parse RC AC");
        let ac = sim
            .run_ac(rustspice_core::AcSweepType::Dec, 10, 1e3, 10e6)
            .expect("run AC");
        assert_eq!(ac.frequencies.len(), 41);
        let out_idx = sim.netlist.find_node("out").expect("out") - 1;
        let rc = 1e3 * 1e-9;
        for (i, &f) in ac.frequencies.iter().enumerate() {
            let w = 2.0 * std::f64::consts::PI * f;
            let denom = 1.0 + (w * rc).powi(2);
            let want_re = 1.0 / denom;
            let want_im = -(w * rc) / denom;
            let (got_re, got_im) = ac.solutions[i][out_idx];
            assert!(
                (got_re - want_re).abs() < 1e-12 && (got_im - want_im).abs() < 1e-12,
                "f={f:e}: got ({got_re:e}, {got_im:e}) vs want ({want_re:e}, {want_im:e})"
            );
        }
    }

    #[test]
    fn noise_rc_lowpass_matches_kt_over_c_and_johnson_formula() {
        let deck = r#"RC Low-Pass Noise
V1 in 0 DC 1 AC 1
R1 in out 1k
C1 out 0 1n
.noise v(out) V1 dec 10 1k 10meg
.end
"#;
        let mut sim = Simulator::from_spice(deck).expect("parse RC noise");
        let out_node = sim.netlist.find_node("out").expect("out");
        let noise = sim
            .run_noise(
                out_node,
                0,
                "V1",
                rustspice_core::AcSweepType::Dec,
                10,
                1e3,
                10e6,
            )
            .expect("run noise");
        assert_eq!(noise.frequencies.len(), 41);
        // At 1 kHz: onoise ≈ 4.071291e-9 V/sqrt(Hz), inoise ≈ 4.071372e-9 V/sqrt(Hz)
        assert!((noise.onoise_spectrum[0] - 4.071_291e-9).abs() < 1e-13);
        assert!((noise.inoise_spectrum[0] - 4.071_372e-9).abs() < 1e-13);
        // Integrated output noise over [1k, 10M]: 2.018992e-6 V
        assert!((noise.onoise_total - 2.018_992e-6).abs() < 1e-10);
    }

    #[test]
    fn sp_2port_resistive_network_matches_exact_s_and_noise_figure() {
        // Series R = 50 Ohm between 50-Ohm ports at T = T0 = 290 K (16.85 C):
        // S11 = S22 = 1/3, S21 = S12 = 2/3, NF = 10*log10(2) = 3.0103 dB.
        let deck = r#"Series 50 Ohm SP + NF
.temp 16.85
V1 in 0 DC 0 AC 1 portnum 1 z0 50
R1 in out 50
V2 out 0 DC 0 portnum 2 z0 50
.sp lin 3 1G 3G 1
.end
"#;
        let mut sim = Simulator::from_spice(deck).expect("parse SP");
        let sp = sim
            .run_sp(rustspice_core::AcSweepType::Lin, 3, 1e9, 3e9, true, false)
            .expect("run SP");
        assert_eq!(sp.num_ports, 2);
        assert_eq!(sp.frequencies.len(), 3);
        let want_nf = 10.0 * 2.0_f64.log10();
        for i in 0..3 {
            let s = &sp.s_matrices[i];
            assert!((s[0].0 - 1.0 / 3.0).abs() < 1e-12 && s[0].1.abs() < 1e-12);
            assert!((s[2].0 - 2.0 / 3.0).abs() < 1e-12 && s[2].1.abs() < 1e-12);
            assert!(
                (sp.nf_db[i] - want_nf).abs() < 1e-6,
                "NF={} vs {want_nf}",
                sp.nf_db[i]
            );
            assert!((sp.rollett_k[i] - 1.0).abs() < 1e-12);
        }
    }

    #[test]
    fn sp_touchstone_nport_twiss_noise_and_circuit_adjoint_match_central_fd() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_dir =
            std::env::temp_dir().join(format!("rustspice_sp_adj_{}_{id}", std::process::id()));
        std::fs::create_dir_all(&tmp_dir).expect("mkdir");
        let s2p_path = tmp_dir.join("series_rl.s2p");

        // Build an exact Touchstone .s2p for a lossy inductor (R=10 Ohm, L=1 nH) at 10 GHz
        let write_s2p = |path: &std::path::Path, dy: [(f64, f64); 4]| {
            // Exact Y(10 GHz) for R=10, L=1nH + perturbation dy, converted to Y-param Touchstone!
            let f = 10.0e9_f64;
            let w = 2.0 * std::f64::consts::PI * f;
            let z_re = 10.0_f64;
            let z_im = w * 1.0e-9;
            let d = z_re * z_re + z_im * z_im;
            let y_s = (z_re / d, -z_im / d);
            let y = [
                (y_s.0 + dy[0].0, y_s.1 + dy[0].1),
                (-y_s.0 + dy[1].0, -y_s.1 + dy[1].1),
                (-y_s.0 + dy[2].0, -y_s.1 + dy[2].1),
                (y_s.0 + dy[3].0, y_s.1 + dy[3].1),
            ];
            // Touchstone 2-port order: Y11 Y21 Y12 Y22
            let txt = format!(
                "# GHZ Y RI R 50\n10.0 {} {} {} {} {} {} {} {}\n",
                y[0].0, y[0].1, y[2].0, y[2].1, y[1].0, y[1].1, y[3].0, y[3].1
            );
            std::fs::write(path, txt).expect("write s2p");
        };
        write_s2p(&s2p_path, [(0.0, 0.0); 4]);

        let make_deck = |path: &std::path::Path| {
            format!(
                r#"Active Stage + Touchstone N-Port Adjoint Test
.temp 16.85
P1 in 0 portnum=1 z0=50
Yem in mid 0 file="{}"
Rbias mid 0 200
Cpar mid 0 0.2p
Gamp out 0 mid 0 0.08
Rout out 0 100
P2 out 0 portnum=2 z0=50
.sp lin 1 10G 10G 1
.end
"#,
                path.display()
            )
        };

        // 1. Compare Touchstone Y-block vs explicit R=10 + L=1nH on S-params AND Twiss NF!
        let ref_deck = r#"Explicit RL Reference
.temp 16.85
P1 in 0 portnum=1 z0=50
Rser in n1 10
Lser n1 mid 1n
Rbias mid 0 200
Cpar mid 0 0.2p
Gamp out 0 mid 0 0.08
Rout out 0 100
P2 out 0 portnum=2 z0=50
.sp lin 1 10G 10G 1
.end
"#;
        let mut sim_ref = Simulator::from_spice(ref_deck).expect("parse ref");
        let sp_ref = sim_ref
            .run_sp(rustspice_core::AcSweepType::Lin, 1, 10e9, 10e9, true, false)
            .expect("run ref");

        let mut sim_em = Simulator::from_spice(&make_deck(&s2p_path)).expect("parse em");
        let sp_em = sim_em
            .run_sp(rustspice_core::AcSweepType::Lin, 1, 10e9, 10e9, true, true)
            .expect("run em");

        for k in 0..4 {
            assert!(
                (sp_em.s_matrices[0][k].0 - sp_ref.s_matrices[0][k].0).abs() < 1e-11
                    && (sp_em.s_matrices[0][k].1 - sp_ref.s_matrices[0][k].1).abs() < 1e-11,
                "S[{k}] mismatch: em={:?} vs ref={:?}",
                sp_em.s_matrices[0][k],
                sp_ref.s_matrices[0][k]
            );
        }
        assert!(
            (sp_em.nf_db[0] - sp_ref.nf_db[0]).abs() < 1e-6,
            "Twiss NF mismatch: em={} vs ref={}",
            sp_em.nf_db[0],
            sp_ref.nf_db[0]
        );
        assert!(
            (sp_em.nf_min_db[0] - sp_ref.nf_min_db[0]).abs() < 1e-6,
            "Twiss NFmin mismatch: em={} vs ref={}",
            sp_em.nf_min_db[0],
            sp_ref.nf_min_db[0]
        );

        // 2. Verify exact circuit adjoint `dS_{q,p} / dY_EM[a,b]` vs central FD to < 1e-7!
        let adj = &sp_em.em_adjoints[0][0];
        assert_eq!(adj.block_ports, 2);
        let h = 1.0e-6_f64;
        for ab in 0..4 {
            let mut dy_p = [(0.0, 0.0); 4];
            let mut dy_m = [(0.0, 0.0); 4];
            dy_p[ab] = (h, 0.0);
            dy_m[ab] = (-h, 0.0);
            let p_plus = tmp_dir.join(format!("p_{ab}.s2p"));
            let p_minus = tmp_dir.join(format!("m_{ab}.s2p"));
            write_s2p(&p_plus, dy_p);
            write_s2p(&p_minus, dy_m);
            let mut sp_p = Simulator::from_spice(&make_deck(&p_plus)).expect("p");
            let res_p = sp_p
                .run_sp(
                    rustspice_core::AcSweepType::Lin,
                    1,
                    10e9,
                    10e9,
                    false,
                    false,
                )
                .expect("run p");
            let mut sp_m = Simulator::from_spice(&make_deck(&p_minus)).expect("m");
            let res_m = sp_m
                .run_sp(
                    rustspice_core::AcSweepType::Lin,
                    1,
                    10e9,
                    10e9,
                    false,
                    false,
                )
                .expect("run m");
            for qp in 0..4 {
                let fd_re = (res_p.s_matrices[0][qp].0 - res_m.s_matrices[0][qp].0) / (2.0 * h);
                let fd_im = (res_p.s_matrices[0][qp].1 - res_m.s_matrices[0][qp].1) / (2.0 * h);
                let (ad_re, ad_im) = adj.ds_dy[qp][ab];
                let err = (ad_re - fd_re).hypot(ad_im - fd_im);
                let scale = fd_re.hypot(fd_im).max(1.0);
                assert!(
                    err / scale < 1e-7,
                    "dS[{qp}]/dY[{ab}] mismatch: adj=({ad_re:e},{ad_im:e}) fd=({fd_re:e},{fd_im:e}) rel={:e}",
                    err / scale
                );
            }
        }
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
