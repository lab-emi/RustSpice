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

use crate::linear::AdaptiveSparseSolver;
use crate::nonlinear::NonlinearSolver;

/// Boltzmann constant (J/K, SI 2019 / ngspice-47).
const K_BOLTZMANN: f64 = 1.380_649e-23;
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
struct ComplexAcSystem {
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
    /// Transmission line dynamic entry index maps (updated per frequency).
    tline_slots: Vec<TlineAcSlots>,
    ltra_slots: Vec<LtraAcSlots>,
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
            tline_slots,
            ltra_slots,
        })
    }

    /// Evaluates $Y(j\omega) = G + j\omega C$ (plus frequency-dependent `T`/`O` stamps) and
    /// computes its numeric complex sparse LU factorization.
    fn factorize_at(&mut self, omega: f64) -> SimResult<()> {
        for i in 0..self.values.len() {
            self.values[i] = c64::new(self.g_base[i], omega * self.c_base[i]);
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
                self.values[slot] = neg_cos * c64::new(sgn, 0.0);
            }
            self.values[tl.eq1_i2] = z_sin;
            for &(slot, sgn) in &tl.eq2_v2 {
                self.values[slot] = neg_y_sin * c64::new(sgn, 0.0);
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
            let zc = c64_sqrt(z_ser / y_sh);
            let yc = c64::new(1.0, 0.0) / zc;
            for &(slot, sgn) in &lt.eq1_v2 {
                self.values[slot] = c64::new(-sgn, 0.0) * cosh_gl;
            }
            self.values[lt.eq1_i1] = c64::new(0.0, 0.0);
            self.values[lt.eq1_i2] = zc * sinh_gl;
            for &(slot, sgn) in &lt.eq2_v2 {
                self.values[slot] = c64::new(-sgn, 0.0) * yc * sinh_gl;
            }
            self.values[lt.eq2_i1] = c64::new(1.0, 0.0);
            self.values[lt.eq2_i2] = cosh_gl;
        }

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
    let re = (0.5 * (r + z.re)).max(0.0).sqrt();
    let im = (0.5 * (r - z.re)).max(0.0).sqrt().copysign(z.im);
    c64::new(re, im)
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
    let mut sys = ComplexAcSystem::assemble(topology, &op.solution)?;
    let mut solutions = Vec::with_capacity(freqs.len());
    for &f in &freqs {
        let omega = 2.0 * std::f64::consts::PI * f;
        sys.factorize_at(omega)?;
        let mut x_f = vec![(0.0, 0.0); dim];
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
                s_v_out += transfer_sq(&lambda, p, n) * s_i;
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

/// Collects frequency-independent thermal & shot current-noise PSDs `(node_p, node_n, A^2/Hz)`
/// at the converged DC operating point `x_op`.
fn collect_white_noise_sources(
    soa: &DeviceSoaBuffer,
    x_op: &[f64],
    temp_kelvin: f64,
) -> Vec<(usize, usize, f64)> {
    let four_kt = 4.0 * K_BOLTZMANN * temp_kelvin;
    let two_q = 2.0 * Q_ELECTRON;
    let mut out = Vec::new();

    // 1. Resistors (including split series resistances `rs`, `rd`, `rb`, `rc`, `re`)
    for i in 0..soa.res_names.len() {
        let g = soa.res_conductance[i];
        if g > 0.0 && g.is_finite() {
            out.push((soa.res_n_pos[i], soa.res_n_neg[i], four_kt * g));
        }
    }

    // 2. Plain diodes: shot noise 2 q |I_d|
    for i in 0..soa.diode_names.len() {
        let id = soa.diode_id[i].abs();
        if id > 0.0 {
            out.push((soa.diode_anode[i], soa.diode_cathode[i], two_q * id));
        }
    }

    // 3. Extended junctions: shot noise 2 q |I_d|
    let vt = soa.temp_vt;
    for j in &soa.ext.junctions {
        let (id, _, _, _) = j.current(j.voltage(x_op), vt);
        let s = two_q * id.abs();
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
                four_kt * (2.0 / 3.0) * gm,
            ));
        }
    }

    // 5. BJTs: base shot noise 2 q |I_b| + collector shot noise 2 q |I_c|
    for q in &soa.ext.bjts {
        let (ic, ib) = q.dc_currents(x_op, vt);
        if ib.abs() > 0.0 {
            out.push((q.base, q.emitter, two_q * ib.abs()));
        }
        if ic.abs() > 0.0 {
            out.push((q.collector, q.emitter, two_q * ic.abs()));
        }
    }

    // 6. JFETs & MESFETs: channel thermal `4 k T * (2/3) * gm` + gate shot noise
    for f in &soa.ext.fets {
        let (gm, igs, igd) = f.dc_noise_params(x_op, vt);
        if gm.abs() > 0.0 {
            out.push((f.drain, f.source, four_kt * (2.0 / 3.0) * gm.abs()));
        }
        if igs.abs() > 0.0 {
            out.push((f.gate, f.source, two_q * igs.abs()));
        }
        if igd.abs() > 0.0 {
            out.push((f.gate, f.drain, two_q * igd.abs()));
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
}
