// SPDX-License-Identifier: Apache-2.0
//! Time-domain Transient Integrator: trapezoidal rule (default), `BDF-1` and variable-step `BDF-2`, with
//! local-truncation-error (LTE) step control, waveform breakpoints, `.ic` / `uic` start points and
//! constant-$h$ LU reuse for linear circuits.
//!
//! # Time control
//!
//! * Output rows sit on the nominal grid `k * tstep` (plus `tstop`, and `tstart` when it is off-grid; with
//!   [`TranOptions::internal_points`] also every accepted step between two rows). A
//!   nonlinear (or memoryless) circuit lands on them, stretching or shortening a step within `[0.5, 1.25] h`;
//!   a linear circuit keeps its step (and its LU factors) and interpolates the rows between accepted steps
//!   (quadratic through the last three accepted points of the current segment, linear right after a
//!   breakpoint). A row that coincides with an accepted step is that step.
//! * Internal steps are bounded by the explicit `tmax` or `min(tstep, (tstop - tstart) / 50)` and chosen from a
//!   divided-difference estimate of the LTE of every capacitor voltage and inductor current
//!   (`h^3 |y'''| / 12` for the trapezoid). A step whose estimate exceeds the tolerance is rejected and
//!   repeated with a smaller step.
//! * Every slope discontinuity of an independent source (PULSE corners, delayed SIN start) is a breakpoint:
//!   the integrator lands on it and restarts with two backward-Euler steps of `h1` and one BDF-2 step of
//!   `phi h1` before it resumes the trapezoid at `2 h1` (all four share one companion factor, so a linear circuit
//!   factors once). The L-stable restart damps the stiff modes excited by the corner, which the trapezoid would
//!   otherwise carry on as a sign-alternating ("ringing") error, and the BDF-2 step hands the trapezoid a
//!   second-order accurate capacitor current / inductor voltage.
//! * A corner where only the slope changes (the start from an operating point is one) excites the stiff modes in
//!   proportion to their time constant, not with the full step of a value jump. Next to a source segment shorter
//!   than `4 hmax` (a fast edge) the restart takes one backward-Euler step of `h1` = 1/32 of the shortest adjacent
//!   segment and goes on with BDF-2: first-order steps of `hmax / 8` across an edge of a few `hmax` would shift the
//!   whole response by a sizeable fraction of a step.

use rustspice_core::{
    netlist::SourceWaveform, CompiledTopology, ComputeBackend, DeviceSoaBuffer, ResourceLimits,
    SimError, SimResult,
};
use serde::{Deserialize, Serialize};

use crate::linear::{AdaptiveSparseSolver, FactorSnapshot};
use crate::nonlinear::NonlinearSolver;

/// Numerical integration scheme for transient differential-algebraic equations (DAEs).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum IntegrationMethod {
    /// First-order A-stable Backward Euler (BDF-1).
    Bdf1,
    /// Second-order A-stable Trapezoidal rule (default in SPICE).
    Trapezoidal,
    /// Second-order L-stable Gear-2 (BDF-2).
    Bdf2,
}

impl IntegrationMethod {
    /// Order of accuracy `p` (the LTE is `O(h^(p+1))`).
    #[inline]
    fn order(self) -> i32 {
        match self {
            Self::Bdf1 => 1,
            Self::Trapezoidal | Self::Bdf2 => 2,
        }
    }
}

/// Configuration options for transient simulation.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TranOptions {
    pub method: IntegrationMethod,
    pub use_predictor: bool,
    /// Relative LTE tolerance (SPICE `reltol`).
    pub reltol: f64,
    /// Absolute LTE tolerance of capacitor voltages in volts (SPICE `vntol`).
    pub vntol: f64,
    /// Smallest absolute LTE tolerance of inductor currents in amperes (SPICE `abstol`).
    pub abstol: f64,
    /// Absolute LTE tolerance for compact-model charge in coulombs (SPICE `chgtol`).
    pub chgtol: f64,
    /// Factor by which the LTE estimate may exceed the tolerance (SPICE `trtol`).
    pub trtol: f64,
    /// Also store every accepted internal step that falls between two output rows (ngspice's rawfile without
    /// `.options interp`), so that edges shorter than `tstep` are resolved. The `k * tstep` rows are written either
    /// way, with the same values. Extra rows stop once only the remaining grid rows fit in the point budget.
    pub internal_points: bool,
    /// Explicitly allow the non-dispersive DC-only approximation of Touchstone blocks.
    #[serde(default)]
    pub allow_dc_only_snp: bool,
}

impl Default for TranOptions {
    fn default() -> Self {
        Self {
            method: IntegrationMethod::Trapezoidal,
            use_predictor: true,
            reltol: 1e-3,
            vntol: 1e-6,
            abstol: 1e-12,
            chgtol: 1e-14,
            trtol: 7.0,
            internal_points: false,
            allow_dc_only_snp: false,
        }
    }
}

/// What a `.tran` card asks for.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct TranSpec {
    /// Output step: rows are written at `k * tstep`.
    pub tstep: f64,
    pub tstop: f64,
    /// First output row (rows before it are integrated but not stored).
    pub tstart: f64,
    /// Upper bound of the internal step (`None`: `min(tstep, (tstop - tstart) / 50)`).
    pub tmax: Option<f64>,
    /// Skip the operating point and start from the element `ic=` / `.ic` values (capacitors and inductors
    /// without one start at zero).
    pub uic: bool,
}

impl TranSpec {
    pub fn new(tstep: f64, tstop: f64) -> Self {
        Self {
            tstep,
            tstop,
            tstart: 0.0,
            tmax: None,
            uic: false,
        }
    }
}

/// Time-domain waveform output from a transient simulation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TranResult {
    pub time_points: Vec<f64>,
    pub waveforms: Vec<Vec<f64>>,
    pub total_nr_iterations: usize,
    pub lu_factorizations: usize,
    /// Internal integration steps that were accepted.
    #[serde(default)]
    pub accepted_steps: usize,
    /// Internal steps repeated with a smaller step (LTE above tolerance or Newton failure).
    #[serde(default)]
    pub rejected_steps: usize,
}

/// Receives the output rows of a transient analysis while it runs (see
/// [`TransientSolver::solve_transient_spec_into`]): a caller that writes the rows out (a rawfile) or reduces them
/// never holds the whole waveform, whose size is `rows x MNA dimension x 8` bytes.
pub trait TranSink {
    /// Called once before the first row (after the start point has been solved), with the exact number of rows
    /// when it is known in advance (always, unless [`TranOptions::internal_points`] is set) and the MNA dimension
    /// (the length of every row's `x`).
    fn begin(&mut self, rows: Option<usize>, dim: usize) -> SimResult<()> {
        let _ = (rows, dim);
        Ok(())
    }

    /// One output row: its time and the full MNA solution there. `x` is only valid during the call. An error stops
    /// the analysis and is returned by it.
    fn row(&mut self, t: f64, x: &[f64]) -> SimResult<()>;
}

/// A [`TranSink`] that drops every row: the analysis runs in memory independent of its length and only the
/// counters of [`TranStats`] remain.
#[derive(Clone, Copy, Debug, Default)]
pub struct DiscardRows;

impl TranSink for DiscardRows {
    #[inline]
    fn row(&mut self, _t: f64, _x: &[f64]) -> SimResult<()> {
        Ok(())
    }
}

/// Counters of a transient analysis whose rows went to a [`TranSink`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TranStats {
    /// Rows handed to the sink.
    pub rows: usize,
    pub total_nr_iterations: usize,
    pub lu_factorizations: usize,
    /// Internal integration steps that were accepted.
    pub accepted_steps: usize,
    /// Internal steps repeated with a smaller step (LTE above tolerance or Newton failure).
    pub rejected_steps: usize,
}

/// The in-memory sink behind [`TransientSolver::solve_transient_spec`] (a [`TranResult`]).
#[derive(Default)]
struct CollectRows {
    time_points: Vec<f64>,
    waveforms: Vec<Vec<f64>>,
}

impl TranSink for CollectRows {
    fn begin(&mut self, rows: Option<usize>, _dim: usize) -> SimResult<()> {
        if let Some(n) = rows {
            self.time_points.reserve_exact(n);
            self.waveforms.reserve_exact(n);
        }
        Ok(())
    }

    fn row(&mut self, t: f64, x: &[f64]) -> SimResult<()> {
        self.time_points.push(t);
        self.waveforms.push(x.to_vec());
        Ok(())
    }
}

/// High-speed Transient Integrator.
pub struct TransientSolver {
    pub options: TranOptions,
    /// Diagnostics from the most recent transient analysis.
    pub diagnostics: Vec<rustspice_core::Diagnostic>,
    /// Work / memory budgets enforced by `solve_transient`.
    pub limits: ResourceLimits,
    rhs_scratch: Vec<f64>,
    /// Capacitor voltages / inductor currents two accepted steps back (`y_{n-2}`), for the LTE estimate.
    cap_v_prev3: Vec<f64>,
    ind_i_prev3: Vec<f64>,
}

/// Fraction of `hmax` used for the first step after a breakpoint (and after `t = 0`): a power of two, so that
/// doubling the step reaches `hmax` exactly.
const RESTART_FRACTION: f64 = 0.125;
/// Fraction of the shortest source segment next to a slope corner used for the first step after it (when that is
/// below `RESTART_FRACTION * hmax`).
const EDGE_FRACTION: f64 = 1.0 / 32.0;
/// Ratio of the BDF-2 step to the backward-Euler step that precedes it after a restart: with `w = phi` (golden
/// ratio, `w^2 = w + 1`) the BDF-2 companion factor `(1 + 2w) / ((1 + w) h_2)` equals the backward-Euler one
/// `1 / h_1`, and the trapezoid step `2 h_1` that follows has it too, so a linear circuit factors its matrix once
/// for all three steps.
const BDF2_STARTUP_RATIO: f64 = std::f64::consts::GOLDEN_RATIO;
/// Largest growth of the step from one accepted step to the next.
const MAX_GROWTH: f64 = 2.0;
/// Smallest reduction after a rejected step (a larger cut would waste the information of the estimate).
const MIN_SHRINK: f64 = 0.2;
/// Safety factor applied to the step the LTE estimate allows.
const SAFETY: f64 = 0.9;
/// Smallest growth worth taking: a step allowed to grow by less is kept as it is.
const MIN_GROWTH: f64 = 1.2;
/// Newton failures tolerated on one step (each one divides the step by 4) before the analysis fails.
const MAX_NEWTON_RETRIES: usize = 24;

/// The output rows of a `.tran` card: `tstart` (when off-grid), then `k * tstep` from `tstart` on, then
/// `tstop`. A tail shorter than `tol_q` steps is merged into the last regular interval, whose row is stamped
/// `tstop` (an accumulated `t += h` used to drift and append sliver steps).
struct OutputGrid {
    tstep: f64,
    tstop: f64,
    n_steps: usize,
    next_k: usize,
    pending_tstart: Option<f64>,
}

impl OutputGrid {
    fn new(tstep: f64, tstop: f64, tstart: f64) -> Self {
        let q = tstop / tstep;
        let tol_q = 1e-9 + 4.0 * f64::EPSILON * q;
        let n_full = (q + tol_q).floor() as usize;
        let tail = tstop - (n_full as f64) * tstep;
        let has_tail = tail > tol_q * tstep;
        let n_steps = n_full.saturating_add(usize::from(has_tail));
        let mut grid = Self {
            tstep,
            tstop,
            n_steps,
            next_k: 0,
            pending_tstart: None,
        };
        if tstart > 0.0 {
            let k0 = ((tstart / tstep) - tol_q).ceil().max(0.0) as usize;
            grid.next_k = k0.min(n_steps);
            if grid.time(grid.next_k) > tstart * (1.0 + 1e-12) {
                grid.pending_tstart = Some(tstart);
            }
        }
        grid
    }

    #[inline]
    fn time(&self, k: usize) -> f64 {
        if k >= self.n_steps {
            self.tstop
        } else {
            (k as f64) * self.tstep
        }
    }

    /// Number of rows still to be written.
    fn remaining(&self) -> usize {
        usize::from(self.pending_tstart.is_some()) + (self.n_steps + 1).saturating_sub(self.next_k)
    }

    fn peek(&self) -> Option<f64> {
        if let Some(t) = self.pending_tstart {
            return Some(t);
        }
        (self.next_k <= self.n_steps).then(|| self.time(self.next_k))
    }

    fn advance(&mut self) {
        if self.pending_tstart.take().is_none() {
            self.next_k += 1;
        }
    }
}

/// Step toward an instant `left` ahead with a proposed step `h_prop`: the instant in one step when it is at most
/// `stretch` times the proposed step away, half of it when it is less than `2 stretch` steps away (two equal
/// steps, no sliver), else the proposed step. Returns the step and whether it lands. A retry after a rejected
/// step plans with `stretch = 1`, so it never comes back to the rejected length.
#[inline]
/// Largest step `hmax / 2^k` not above `h`: a linear circuit only takes these, so the companion matrices it meets
/// are few and come back at every restart (see [`FactorCache`]).
fn quantize_step(h: f64, hmax: f64) -> f64 {
    if h >= hmax {
        return hmax;
    }
    let k = (hmax / h).log2().ceil().min(1000.0);
    hmax * 0.5_f64.powi(k as i32)
}

/// First step after a restart and whether the restart is a fast slope corner (one backward-Euler step instead of
/// two): `prev_seg` / `next_seg` are the lengths of the source segments that end / start at the restart.
fn restart_step(hmax: f64, jump: bool, prev_seg: f64, next_seg: f64) -> (f64, bool) {
    let h1 = RESTART_FRACTION * hmax;
    let edge = EDGE_FRACTION * prev_seg.min(next_seg);
    if !jump && edge < h1 {
        (edge, true)
    } else {
        (h1, false)
    }
}

fn plan_step(left: f64, h_prop: f64, stretch: f64) -> (f64, bool) {
    if h_prop * stretch >= left {
        (left, true)
    } else if 2.0 * stretch * h_prop > left {
        (0.5 * left, false)
    } else {
        (h_prop, false)
    }
}

/// End of a step of length `h` from `t`: `stop` when the step lands on it; the next output row when the step
/// ends within `1e-6 h` of it (the time is snapped to the row so that rounding does not accumulate along a long
/// run of equal steps; the companion models keep `h`, and the shift is far below the truncation error).
#[inline]
fn step_end(t: f64, h: f64, lands: bool, stop: f64, next_row: Option<f64>) -> f64 {
    if lands {
        return stop;
    }
    let end = t + h;
    match next_row {
        Some(row) if (row - end).abs() <= 1e-6 * h => row,
        _ => end,
    }
}

/// Value at `tau` of the polynomial through the points `(t_k, y_k)`: quadratic, or linear when the third time is
/// `NaN` (Lagrange form, evaluated per unknown), written into `out` (its previous contents are replaced).
fn interpolate_row_into(tau: f64, pts: [(f64, &[f64]); 3], out: &mut Vec<f64>) {
    let [(ta, ya), (tb, yb), (tc, yc)] = pts;
    out.clear();
    if tc.is_nan() {
        let wa = (tau - tb) / (ta - tb);
        out.extend(ya.iter().zip(yb).map(|(a, b)| wa * a + (1.0 - wa) * b));
        return;
    }
    let la = (tau - tb) * (tau - tc) / ((ta - tb) * (ta - tc));
    let lb = (tau - ta) * (tau - tc) / ((tb - ta) * (tb - tc));
    let lc = (tau - ta) * (tau - tb) / ((tc - ta) * (tc - tb));
    out.extend(
        ya.iter()
            .zip(yb)
            .zip(yc)
            .map(|((a, b), c)| la * a + lb * b + lc * c),
    );
}

/// Bounds of [`FactorCache`]: entries whose size is known (unrolled / dense factors) and their total bytes, and
/// entries of `faer` factors (each as large as the live factors, so memory stays within that many extra copies).
const FACTOR_CACHE_ENTRIES: usize = 8;
const FACTOR_CACHE_BYTES: usize = 64 << 20;
const FACTOR_CACHE_FAER_ENTRIES: usize = 4;

/// LU factors of a linear circuit for the companion scales the integration revisits: every restart at a source
/// corner climbs the same ladder (backward Euler at `h1`, trapezoid at `2 h1`, `4 h1`, ... up to `hmax`) and lands on
/// the next corner with the same remainder step in every period of a periodic source; refactoring these dominated
/// large linear transients. Least-recently-used eviction within the bounds above.
///
/// The live factors in the solver are the most recently used entry and are never held twice: a hit swaps the cached
/// factors into the solver and the outgoing live ones into the cache, and the live factors move into the cache just
/// before a refactorization would overwrite them. The entries, their order and the evictions are those of a cache
/// that keeps a copy of the live factors as well (the bounds count the live entry), so the factors the integration
/// uses are the same; only the copies are gone.
#[derive(Default)]
struct FactorCache {
    /// Stored entries, oldest use first; never the entry of the live factors.
    entries: Vec<(f64, FactorSnapshot)>,
    /// Scale of the solver's live factors when they are an entry of the cache (its most recently used one).
    live: Option<f64>,
}

impl FactorCache {
    fn same_scale(a: f64, b: f64) -> bool {
        (a - b).abs() <= 1e-9 * b
    }

    /// Makes the cached factors of companion scale `g` the solver's live factors when they are cached; the live
    /// factors they replace stay cached.
    fn restore(&mut self, solver: &mut AdaptiveSparseSolver, g: f64) -> bool {
        let Some(k) = self
            .entries
            .iter()
            .position(|(s, _)| Self::same_scale(*s, g))
        else {
            return false;
        };
        let (s, snap) = self.entries.remove(k);
        match solver.swap_factors(snap) {
            Ok(prev) => {
                if let (Some(f), Some(prev)) = (self.live.take(), prev) {
                    self.entries.push((f, prev));
                }
                self.live = Some(s);
                true
            }
            // factors of an outdated pivot schedule / symbolic structure are dropped
            Err(_) => false,
        }
    }

    /// Moves the live factors into the stored entries: the solver is about to refactorize, which overwrites them.
    fn stash_live(&mut self, solver: &mut AdaptiveSparseSolver) {
        if let Some(f) = self.live.take() {
            if let Some(snap) = solver.take_factors() {
                self.entries.push((f, snap));
            }
        }
    }

    /// Discards all cached LU factorizations (required when a dynamic bridge resistor changes).
    fn clear(&mut self) {
        self.entries.clear();
        self.live = None;
    }

    /// Makes the solver's freshly factored live factors (holding `known_bytes`, `None` for `faer` factors) the entry
    /// of scale `g`, evicting the least recently used entries beyond the bounds.
    fn insert_live(&mut self, g: f64, known_bytes: Option<usize>) {
        self.entries.retain(|(s, _)| !Self::same_scale(*s, g));
        let (max_entries, max_bytes) = match known_bytes {
            Some(_) => (FACTOR_CACHE_ENTRIES, FACTOR_CACHE_BYTES),
            None => (FACTOR_CACHE_FAER_ENTRIES, usize::MAX),
        };
        let bytes = |e: &[(f64, FactorSnapshot)]| -> usize {
            e.iter().map(|(_, f)| f.known_bytes().unwrap_or(0)).sum()
        };
        let need = known_bytes.unwrap_or(0);
        if need > max_bytes {
            return;
        }
        while !self.entries.is_empty()
            && (self.entries.len() >= max_entries || bytes(&self.entries) + need > max_bytes)
        {
            self.entries.remove(0);
        }
        self.live = Some(g);
    }
}

/// Where the integration restarts its order (BE twice, then BDF-2, then the configured method).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// First backward-Euler step (the only one at a fast slope corner).
    Startup,
    /// Second backward-Euler step (same `h`): damps what is left of the stiff modes the corner excited, so that
    /// the BDF-2 step does not see the pre-corner amplitude in its history.
    Damping,
    /// BDF-2 step: second-order capacitor currents / inductor voltages for the trapezoid.
    Second,
    Running,
}

impl TransientSolver {
    pub fn new(options: TranOptions) -> Self {
        Self {
            options,
            diagnostics: Vec::new(),
            limits: ResourceLimits::default(),
            rhs_scratch: Vec::new(),
            cap_v_prev3: Vec::new(),
            ind_i_prev3: Vec::new(),
        }
    }

    fn check_touchstone(&mut self, topo: &CompiledTopology) -> SimResult<()> {
        self.diagnostics.clear();
        let Some(block) = topo.soa.ext.touchstone_nports.first() else {
            return Ok(());
        };
        let reason = format!(
            "{}: Touchstone .sNp models in .tran require a passive Vector-Fitted subcircuit (rustems fit --out-spice)",
            block.name
        );
        if !self.options.allow_dc_only_snp {
            return Err(SimError::TransientFailure {
                time: 0.0,
                reason: format!(
                    "{reason}. Use --allow-dc-only-snp only for a DC-only approximation."
                ),
            });
        }
        let warning = rustspice_core::Diagnostic {
            line: 0,
            severity: rustspice_core::Severity::Warning,
            code: "dc_only_snp".into(),
            message: format!(
                "{reason}. WARNING: --allow-dc-only-snp uses ONLY DC conductance for every Y block and ignores all frequency dependence."
            ),
        };
        eprintln!("{}", warning.render());
        self.diagnostics.push(warning);
        Ok(())
    }

    /// Runs a transient analysis from `t = 0.0` to `tstop` with output step `tstep`, starting from the
    /// operating point (with `initial_conditions` forced while it is solved).
    #[allow(clippy::too_many_arguments)]
    pub fn solve_transient(
        &mut self,
        topo: &mut CompiledTopology,
        backend: &dyn ComputeBackend,
        linear_solver: &mut AdaptiveSparseSolver,
        nonlinear_solver: &mut NonlinearSolver,
        tstep: f64,
        tstop: f64,
        initial_conditions: &rustc_hash::FxHashMap<usize, f64>,
    ) -> SimResult<TranResult> {
        self.solve_transient_spec(
            topo,
            backend,
            linear_solver,
            nonlinear_solver,
            &TranSpec::new(tstep, tstop),
            initial_conditions,
        )
    }

    /// Runs the transient analysis a `.tran` card describes (see [`TranSpec`]) and returns every output row in
    /// memory. Use [`Self::solve_transient_spec_into`] when the rows are written out or reduced as they come.
    pub fn solve_transient_spec(
        &mut self,
        topo: &mut CompiledTopology,
        backend: &dyn ComputeBackend,
        linear_solver: &mut AdaptiveSparseSolver,
        nonlinear_solver: &mut NonlinearSolver,
        spec: &TranSpec,
        initial_conditions: &rustc_hash::FxHashMap<usize, f64>,
    ) -> SimResult<TranResult> {
        let mut rows = CollectRows::default();
        let stats = self.solve_transient_spec_into(
            topo,
            backend,
            linear_solver,
            nonlinear_solver,
            spec,
            initial_conditions,
            &mut rows,
        )?;
        Ok(TranResult {
            time_points: rows.time_points,
            waveforms: rows.waveforms,
            total_nr_iterations: stats.total_nr_iterations,
            lu_factorizations: stats.lu_factorizations,
            accepted_steps: stats.accepted_steps,
            rejected_steps: stats.rejected_steps,
        })
    }

    /// [`Self::solve_transient_spec`] handing every output row to `sink` as soon as it is known instead of storing
    /// it: memory does not grow with the number of rows. The rows are the same, bit for bit.
    #[allow(clippy::too_many_arguments)]
    pub fn solve_transient_spec_into(
        &mut self,
        topo: &mut CompiledTopology,
        backend: &dyn ComputeBackend,
        linear_solver: &mut AdaptiveSparseSolver,
        nonlinear_solver: &mut NonlinearSolver,
        spec: &TranSpec,
        initial_conditions: &rustc_hash::FxHashMap<usize, f64>,
        sink: &mut dyn TranSink,
    ) -> SimResult<TranStats> {
        self.check_touchstone(topo)?;
        // SPICE timing defaults (PULSE rise / fall = tstep, SIN frequency = 1/tstop, ...) depend on this `.tran`
        // card: resolve them on the source tables for this run and put the card values back afterwards
        let soa = &mut topo.soa;
        let timed = soa
            .vsrc_waveforms
            .iter()
            .chain(soa.isrc_waveforms.iter())
            .any(|w| !matches!(w, SourceWaveform::Dc(_)));
        let saved = timed.then(|| (soa.vsrc_waveforms.clone(), soa.isrc_waveforms.clone()));
        if timed {
            for w in soa
                .vsrc_waveforms
                .iter_mut()
                .chain(soa.isrc_waveforms.iter_mut())
            {
                w.resolve_defaults(spec.tstep, spec.tstop);
            }
        }
        let result = self.run_spec(
            topo,
            backend,
            linear_solver,
            nonlinear_solver,
            spec,
            initial_conditions,
            sink,
        );
        if let Some((v, i)) = saved {
            topo.soa.vsrc_waveforms = v;
            topo.soa.isrc_waveforms = i;
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn run_spec(
        &mut self,
        topo: &mut CompiledTopology,
        backend: &dyn ComputeBackend,
        linear_solver: &mut AdaptiveSparseSolver,
        nonlinear_solver: &mut NonlinearSolver,
        spec: &TranSpec,
        initial_conditions: &rustc_hash::FxHashMap<usize, f64>,
        sink: &mut dyn TranSink,
    ) -> SimResult<TranStats> {
        let TranSpec {
            tstep,
            tstop,
            tstart,
            tmax,
            uic,
        } = *spec;
        if !(tstep.is_finite() && tstop.is_finite()) {
            return Err(SimError::TransientFailure {
                time: 0.0,
                reason: format!(
                    "tstep and tstop must be finite (tstep = {tstep}, tstop = {tstop})"
                ),
            });
        }
        if tstep <= 0.0 || tstop <= 0.0 {
            return Err(SimError::TransientFailure {
                time: 0.0,
                reason: "tstep and tstop must be positive".to_string(),
            });
        }
        let tstart = if tstart.is_finite() && tstart > 0.0 {
            tstart
        } else {
            0.0
        };
        if tstart >= tstop {
            return Err(SimError::TransientFailure {
                time: 0.0,
                reason: format!("tstart ({tstart:e}) must be smaller than tstop ({tstop:e})"),
            });
        }

        let dim = topo.soa.mna_dim;
        self.rhs_scratch.resize(dim, 0.0);

        // Budget check BEFORE any work or allocation: `tstop / tstep` can be 1e12 or 1e300.
        let est_points = ((tstop - tstart) / tstep).ceil() + 2.0;
        self.limits
            .check_points("transient_points", est_points, dim)?;
        let point_cap = self.limits.point_cap(dim);
        // Internal steps are not stored, but they are work: bound them as well (Rule 9).
        let step_budget = (64.0 * est_points).max(4_000_000.0) as u64;

        let mut hmax = tmax
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or_else(|| tstep.min((tstop - tstart) / 50.0));
        if let Some(min_td) = topo.soa.ext.min_tline_delay() {
            hmax = hmax.min(0.5 * min_td);
        }
        // Breakpoints closer than this are one instant; steps shorter than `hmin` are never forced.
        let teps = 1e-9 * hmax;
        let hmin = 1e-12 * hmax;

        // 1. Start point at t = 0
        topo.soa.update_sources_at_time(Some(0.0));
        let (mut x, start_iters) = if uic {
            self.uic_start(
                topo,
                backend,
                linear_solver,
                nonlinear_solver,
                hmax,
                initial_conditions,
            )?
        } else {
            self.op_start(
                topo,
                backend,
                linear_solver,
                nonlinear_solver,
                initial_conditions,
            )?
        };
        self.cap_v_prev3.clear();
        self.cap_v_prev3.extend_from_slice(&topo.soa.cap_v_prev);
        self.ind_i_prev3.clear();
        self.ind_i_prev3.extend_from_slice(&topo.soa.ind_i_prev);

        let mut grid = OutputGrid::new(tstep, tstop, tstart);
        // without internal points the grid is every row there will be (`remaining` is exact)
        sink.begin(
            (!self.options.internal_points).then_some(grid.remaining()),
            dim,
        )?;
        // rows handed to the sink, the time of the last one, and the buffer of interpolated rows
        let mut n_rows = 0usize;
        let mut last_row_t: Option<f64> = None;
        let mut row_buf: Vec<f64> = Vec::with_capacity(dim);
        if grid.peek() == Some(0.0) {
            sink.row(0.0, &x)?;
            n_rows += 1;
            last_row_t = Some(0.0);
            grid.advance();
        }

        topo.soa.is_transient = true;
        linear_solver.invalidate_factorization();

        let method_cfg = self.options.method;
        let mut h_next = RESTART_FRACTION * hmax;
        // Refresh static-pivot symbolic LU with the transient companion conductances stamped on the diagonal so
        // capacitor/inductor meshes and ladders select diagonally dominant pivots rather than the open-cap /
        // short-inductor DC operating-point pivots.
        if !topo.soa.cap_names.is_empty()
            || !topo.soa.ind_names.is_empty()
            || !topo.soa.rf_series.is_empty()
            || topo.soa.ext.has_tlines()
        {
            Self::update_companion(topo, IntegrationMethod::Bdf1, h_next, 0.0);
            backend.evaluate_devices(&mut topo.soa, &x)?;
            backend.stamp_jacobian(&topo.soa, &mut topo.jacobian, &mut self.rhs_scratch)?;
            linear_solver.refresh_for_transient(&topo.jacobian);
            linear_solver.invalidate_factorization();
            topo.soa.ext.restore_committed_state();
        }

        let is_linear = topo.soa.is_linear() && topo.soa.ext.ltra.is_empty();
        let has_reactive = !topo.soa.cap_names.is_empty()
            || !topo.soa.ind_names.is_empty()
            || topo.soa.ext.stores_charge()
            || !topo.soa.rf_series.is_empty()
            || topo.soa.ext.has_tlines();
        // a linear circuit keeps its steps on the `hmax / 2^k` ladder
        let quantized = is_linear && has_reactive;
        let land_rows = !is_linear || !has_reactive;
        let mut x_acc = x.clone();
        let mut x_acc_prev = x.clone();
        let mut x_acc_prev2 = x.clone();
        let mut total_nr_iterations = start_iters;
        let mut lu_factorizations = 1usize;
        let mut accepted_steps = 0usize;
        let mut rejected_steps = 0usize;
        // Accepted times t_n, t_{n-1}, t_{n-2} and how many of them lie after the last restart.
        let mut t_hist = [0.0_f64; 3];
        let mut n_hist = 1usize;
        let mut stage = Stage::Startup;
        // `g_scale` of the factorization a linear circuit may reuse (`None`: no reusable factorization).
        let mut factored_scale: Option<f64> = None;
        let mut factor_cache = FactorCache::default();
        // a source jumped at the last restart point: the rows inside the first step after it take that step's
        // (post-jump) solution
        let mut jump_restart = false;
        let mut next_src_bp = Self::next_source_breakpoint(&topo.soa, 0.0, teps, tstop);
        // The start is a restart too: a jump when the states are imposed (`uic`) or a source steps at t = 0, a slope
        // corner after an operating point (every derivative is zero there).
        let start_jump = uic || Self::sources_jump_at(&topo.soa, 0.0, teps);
        let (h1, mut fast_edge) = restart_step(
            hmax,
            start_jump,
            f64::INFINITY,
            next_src_bp.unwrap_or(f64::INFINITY),
        );
        h_next = h1;
        // start of the source segment that ends at the next restart
        let mut last_bp = 0.0_f64;
        if let Some(bp) = next_src_bp {
            h_next = h_next.min(0.25 * bp).max(hmin);
            if quantized {
                h_next = quantize_step(h_next, hmax).max(hmin);
            }
        }

        let mut t = 0.0_f64;
        while grid.peek().is_some() {
            if n_rows as u64 >= point_cap {
                return Err(SimError::ResourceLimit {
                    resource: "transient_points",
                    requested: format!(
                        "more than {point_cap} time points (stopped at t = {t:.6e} s)"
                    ),
                    limit: format!("{point_cap} points (max_points / max_result_bytes)"),
                    hint: "enlarge the step, shorten the analysis, or raise --max-points / --max-result-mib"
                        .to_string(),
                });
            }
            if (accepted_steps + rejected_steps) as u64 >= step_budget {
                return Err(SimError::ResourceLimit {
                    resource: "transient_steps",
                    requested: format!(
                        "more than {step_budget} internal steps (stopped at t = {t:.6e} s)"
                    ),
                    limit: format!("{step_budget} steps (64 per output row, at least 4e6)"),
                    hint: "the circuit needs far smaller steps than tstep; enlarge tstep or shorten the analysis"
                        .to_string(),
                });
            }

            // Next instant the step must land on: the next source breakpoint, else `tstop`.
            let (stop, stop_is_bp) = match next_src_bp {
                Some(bp) if bp < tstop - teps => (bp, true),
                _ => (tstop, false),
            };
            let left = stop - t;
            if left <= teps {
                // an instant that coincides with the current time: write its rows (all remaining ones at
                // `tstop`) and move on to the next breakpoint
                while let Some(t_out) = grid.peek() {
                    if stop_is_bp && t_out > t + teps {
                        break;
                    }
                    sink.row(t_out, &x_acc)?;
                    n_rows += 1;
                    last_row_t = Some(t_out);
                    grid.advance();
                }
                if stop_is_bp {
                    next_src_bp = Self::next_source_breakpoint(&topo.soa, t, teps, tstop);
                }
                continue;
            }

            let step_method = match (stage, method_cfg) {
                (_, IntegrationMethod::Bdf1) | (Stage::Startup | Stage::Damping, _) => {
                    IntegrationMethod::Bdf1
                }
                (Stage::Second, _) => IntegrationMethod::Bdf2,
                (Stage::Running, m) => m,
            };
            let h_prev = t_hist[0] - t_hist[1];
            let mut h_prop = h_next.min(hmax).max(hmin);
            if step_method == IntegrationMethod::Bdf2 && n_hist >= 2 && h_prev > 0.0 {
                // variable-step BDF-2 is zero-stable for h / h_prev < 1 + sqrt(2)
                h_prop = h_prop.min(2.0 * h_prev);
            }
            // The instant this step aims at: the breakpoint / `tstop`, or, for a nonlinear (or memoryless)
            // circuit, the next output row before it (its solution has kinks that no interpolation follows, and
            // it factors its matrix at every Newton iteration anyway). A linear circuit keeps its step and its LU
            // factors and interpolates the rows.
            let (stop, stop_is_bp) = match grid.peek() {
                Some(row) if land_rows && row < stop - teps => (row, false),
                _ => (stop, stop_is_bp),
            };
            let (mut h, mut lands) = plan_step(stop - t, h_prop, 1.25);
            let mut newton_retries = 0usize;
            let (r, order) = loop {
                let t_new = step_end(t, h, lands, stop, grid.peek());
                // a step that lands on a breakpoint sees the sources' left limits there (a jump belongs to the
                // next step)
                let t_src = if lands && stop_is_bp {
                    t_new - teps
                } else {
                    t_new
                };
                topo.soa.update_sources_at_time(Some(t_src));
                let g_scale = Self::update_companion(topo, step_method, h, h_prev);

                // Steps that land on the grid differ from `tstep` by a few ulps of `t` (2e-12 relative at 1e4
                // rows): a companion conductance 1e-9 off the factored one changes the solution far below the
                // Newton tolerance, so the factors are reused.
                let solved = if is_linear
                    && factored_scale.is_some_and(|g| (g - g_scale).abs() <= 1e-9 * g_scale)
                    && linear_solver.has_valid_factorization()
                {
                    self.solve_linear_cached(topo, linear_solver, &mut x)
                        .map(|()| 1usize)
                } else if is_linear && factor_cache.restore(linear_solver, g_scale) {
                    factored_scale = Some(g_scale);
                    self.solve_linear_cached(topo, linear_solver, &mut x)
                        .map(|()| 1usize)
                } else {
                    if is_linear {
                        // the factorization below overwrites the live factors: keep them cached
                        factor_cache.stash_live(linear_solver);
                    }
                    // initial guess for Newton: extrapolation of the last accepted points
                    if self.options.use_predictor
                        && !is_linear
                        && stage == Stage::Running
                        && n_hist >= 2
                        && h_prev > 0.0
                    {
                        let tn = t + h;
                        let [t0, t1, t2] = t_hist;
                        if n_hist >= 3 {
                            // quadratic through the last three accepted points: the second-order methods' own
                            // order, so the guess is already close to the converged step
                            let l0 = (tn - t1) * (tn - t2) / ((t0 - t1) * (t0 - t2));
                            let l1 = (tn - t0) * (tn - t2) / ((t1 - t0) * (t1 - t2));
                            let l2 = (tn - t0) * (tn - t1) / ((t2 - t0) * (t2 - t1));
                            for i in 0..dim {
                                x[i] = l0 * x_acc[i] + l1 * x_acc_prev[i] + l2 * x_acc_prev2[i];
                            }
                        } else {
                            let ratio = (h / h_prev).min(1.0);
                            for i in 0..dim {
                                x[i] = x_acc[i] + ratio * (x_acc[i] - x_acc_prev[i]);
                            }
                        }
                    } else {
                        x.copy_from_slice(&x_acc);
                    }
                    // Junction limiting (pnjlim) must be relative to the last converged step, not to the
                    // extrapolated guess: a predictor that overshoots a switching edge would otherwise start
                    // Newton unlimited, deep in the exponential.
                    NonlinearSolver::sync_device_voltages(topo, &x_acc);
                    let res = nonlinear_solver
                        .solve_in_place(topo, backend, linear_solver, &mut x)
                        .map(|(iters, _)| iters);
                    if is_linear {
                        factored_scale = res.is_ok().then_some(g_scale);
                        if res.is_ok() {
                            if let Some(bytes) = linear_solver.live_factor_bytes() {
                                factor_cache.insert_live(g_scale, bytes);
                            }
                        }
                    }
                    if let Ok(iters) = res {
                        lu_factorizations += iters;
                    }
                    res
                };

                match solved {
                    Ok(iters) => {
                        total_nr_iterations += iters;
                        if let Err(SimError::NonFiniteSolution { unknown }) =
                            NonlinearSolver::ensure_finite(&x)
                        {
                            return Err(SimError::TransientFailure {
                                time: t_new,
                                reason: format!(
                                    "non-finite value (overflow or NaN) in MNA unknown {unknown}"
                                ),
                            });
                        }
                    }
                    Err(e @ SimError::OsdiError(_)) => return Err(e),
                    Err(e) => {
                        newton_retries += 1;
                        rejected_steps += 1;
                        if newton_retries > MAX_NEWTON_RETRIES || h * 0.25 < hmin {
                            return Err(SimError::TransientFailure {
                                time: t_new,
                                reason: format!("Step convergence failed after retries: {e}"),
                            });
                        }
                        (h, lands) = plan_step(stop - t, h * 0.25, 1.0);
                        x.copy_from_slice(&x_acc);
                        NonlinearSolver::sync_device_voltages(topo, &x_acc);
                        topo.soa.ext.restore_committed_state();
                        continue;
                    }
                }

                topo.soa.ext.refresh_osdi_charges(&x, t_new)?;
                // LTE estimate (none on the backward-Euler restart steps: too little history on this side of the
                // corner; the BDF-2 step is checked once two steps lie after it)
                let order = step_method.order();
                let r = if !has_reactive || matches!(stage, Stage::Startup | Stage::Damping) {
                    0.0
                } else {
                    self.lte_ratio(topo, &x, step_method, h, t_new, &t_hist, n_hist)
                };
                if r > 1.0 && h > hmin * 4.0 {
                    rejected_steps += 1;
                    let fit = r.powf(-1.0 / f64::from(order + 1));
                    let shrink = (SAFETY * fit).clamp(MIN_SHRINK, SAFETY);
                    let mut h_try = (h * shrink).max(hmin);
                    if quantized {
                        h_try = quantize_step(h_try, hmax).max(hmin);
                    }
                    (h, lands) = plan_step(stop - t, h_try, 1.0);
                    x.copy_from_slice(&x_acc);
                    NonlinearSolver::sync_device_voltages(topo, &x_acc);
                    topo.soa.ext.restore_committed_state();
                    continue;
                }
                break (r, order);
            };

            // 2. Accept the step, writing the rows it passes
            let t_new = step_end(t, h, lands, stop, grid.peek());
            while let Some(t_out) = grid.peek() {
                if t_out > t_new + teps || n_rows as u64 >= point_cap {
                    break;
                }
                if (t_out - t_new).abs() <= teps || (jump_restart && stage == Stage::Startup) {
                    sink.row(t_out, &x)?;
                } else {
                    let third = if n_hist >= 2 {
                        (t_hist[1], x_acc_prev.as_slice())
                    } else {
                        (f64::NAN, x_acc.as_slice())
                    };
                    interpolate_row_into(t_out, [(t_new, &x), (t, &x_acc), third], &mut row_buf);
                    sink.row(t_out, &row_buf)?;
                }
                n_rows += 1;
                last_row_t = Some(t_out);
                grid.advance();
            }
            // an accepted step between two rows: the solution there is exact, not interpolated
            if self.options.internal_points
                && t_new >= tstart
                && last_row_t.is_none_or(|tl| t_new > tl + teps)
                && grid.peek().is_some_and(|tr| t_new < tr - teps)
                && ((n_rows + grid.remaining()) as u64) < point_cap
            {
                sink.row(t_new, &x)?;
                n_rows += 1;
                last_row_t = Some(t_new);
            }
            self.cap_v_prev3.copy_from_slice(&topo.soa.cap_v_prev2);
            self.ind_i_prev3.copy_from_slice(&topo.soa.ind_i_prev2);
            Self::commit_reactive_history(topo, t_new, &x);
            x_acc_prev2.copy_from_slice(&x_acc_prev);
            x_acc_prev.copy_from_slice(&x_acc);
            x_acc.copy_from_slice(&x);
            t_hist = [t_new, t_hist[0], t_hist[1]];
            n_hist = (n_hist + 1).min(4);
            accepted_steps += 1;
            t = t_new;

            // next step: what the estimate allows, never more than twice the step that was planned
            let fit = if r > (SAFETY / MAX_GROWTH).powi(order + 1) {
                (SAFETY * r.powf(-1.0 / f64::from(order + 1))).clamp(MIN_SHRINK, MAX_GROWTH)
            } else {
                MAX_GROWTH
            };
            // small changes are not worth a new factorization: a linear circuit's step only doubles (when the
            // estimate allows it) or stays, so it stays on the `hmax / 2^k` ladder
            let grow = if quantized {
                if fit >= 2.0 {
                    2.0
                } else {
                    1.0
                }
            } else if (1.0..MIN_GROWTH).contains(&fit) {
                1.0
            } else {
                fit
            };
            h_next = match stage {
                // the BDF-2 and first trapezoid steps after a restart share the backward-Euler companion factor
                Stage::Startup if fast_edge => h * BDF2_STARTUP_RATIO,
                Stage::Startup => h,
                Stage::Damping => h * BDF2_STARTUP_RATIO,
                // unless the estimate of the BDF-2 step asks for less
                Stage::Second if fit < 2.0 / BDF2_STARTUP_RATIO => {
                    if quantized {
                        quantize_step(h * fit, hmax)
                    } else {
                        h * fit
                    }
                }
                Stage::Second => h * (2.0 / BDF2_STARTUP_RATIO),
                _ => h * grow,
            };
            stage = match stage {
                Stage::Startup if fast_edge => Stage::Second,
                Stage::Startup => Stage::Damping,
                Stage::Damping => Stage::Second,
                Stage::Second | Stage::Running => Stage::Running,
            };

            // the first step after the restart is done
            jump_restart = false;
            if lands && stop_is_bp {
                jump_restart = Self::sources_jump_at(&topo.soa, t, teps);
                // restart the order at the corner: its left history says nothing about the right side
                let gap = Self::next_source_breakpoint(&topo.soa, t, teps, tstop);
                let (h1, fast) = restart_step(
                    hmax,
                    jump_restart,
                    t - last_bp,
                    gap.map_or(f64::INFINITY, |g| g - t),
                );
                fast_edge = fast;
                last_bp = t;
                let mut h1 = h1.min(h_next);
                if let Some(g) = gap {
                    h1 = h1.min(0.25 * (g - t));
                }
                if quantized {
                    h1 = quantize_step(h1, hmax);
                }
                h_next = h1.max(hmin);
                next_src_bp = gap;
                stage = Stage::Startup;
                n_hist = 1;
            }
        }

        topo.soa.is_transient = false;
        Ok(TranStats {
            rows: n_rows,
            total_nr_iterations,
            lu_factorizations,
            accepted_steps,
            rejected_steps,
        })
    }

    /// Operating-point start: the DC solution at `t = 0` with every `.ic` node clamped to its value while it is
    /// solved. Capacitors start at the solved voltage with zero current (the first step after `t = 0` is
    /// backward Euler, which does not use the current).
    fn op_start(
        &mut self,
        topo: &mut CompiledTopology,
        backend: &dyn ComputeBackend,
        linear_solver: &mut AdaptiveSparseSolver,
        nonlinear_solver: &mut NonlinearSolver,
        initial_conditions: &rustc_hash::FxHashMap<usize, f64>,
    ) -> SimResult<(Vec<f64>, usize)> {
        topo.soa.is_transient = false;
        NonlinearSolver::check_dc_solvable_with_ic(&topo.soa, Some(initial_conditions))?;
        topo.soa.set_ic_clamps(true);
        // Initial solution: Newton, then gmin stepping, then source stepping (as for `.op`)
        let op = nonlinear_solver.solve_op_at_current_sources(topo, backend, linear_solver);
        topo.soa.set_ic_clamps(false);
        let op = op?;
        let x = op.solution;
        Self::initialize_history(topo, &x)?;
        Ok((x, op.iterations))
    }

    fn initialize_history(topo: &mut CompiledTopology, x: &[f64]) -> SimResult<()> {
        for i in 0..topo.soa.cap_names.len() {
            let vp = DeviceSoaBuffer::node_voltage(x, topo.soa.cap_n_pos[i]);
            let vn = DeviceSoaBuffer::node_voltage(x, topo.soa.cap_n_neg[i]);
            let vc0 = vp - vn;
            topo.soa.cap_v_prev[i] = vc0;
            topo.soa.cap_v_prev2[i] = vc0;
            topo.soa.cap_i_prev[i] = 0.0;
        }
        for i in 0..topo.soa.ind_names.len() {
            let il0 = x[topo.soa.ind_branch_idx[i]];
            let vp = DeviceSoaBuffer::node_voltage(x, topo.soa.ind_n_pos[i]);
            let vn = DeviceSoaBuffer::node_voltage(x, topo.soa.ind_n_neg[i]);
            topo.soa.ind_i_prev[i] = il0;
            topo.soa.ind_i_prev2[i] = il0;
            topo.soa.ind_v_prev[i] = vp - vn;
        }
        let vt = topo.soa.temp_vt;
        for k in 0..topo.soa.rf_series.len() {
            let (state, rate) = topo.soa.rf_series[k].state(&topo.soa, x);
            topo.soa.rf_series[k].history = [state; 3];
            topo.soa.rf_series[k].rate = rate;
        }
        topo.soa.ext.start_charges(x, vt)?;
        Ok(())
    }

    /// `uic` start: no operating point. Every capacitor starts at its `ic=` voltage (else the difference of the
    /// `.ic` values of its nodes, an unlisted node counting as 0 V) and every inductor at its `ic=` current
    /// (else 0 A). The `t = 0` row is the circuit solved with those states imposed (capacitors as stiff
    /// voltage sources, inductors as stiff current sources: the companion models of a backward-Euler step of
    /// `1e-9 hmax`), so node voltages and branch currents are consistent with them.
    fn uic_start(
        &mut self,
        topo: &mut CompiledTopology,
        backend: &dyn ComputeBackend,
        linear_solver: &mut AdaptiveSparseSolver,
        nonlinear_solver: &mut NonlinearSolver,
        hmax: f64,
        initial_conditions: &rustc_hash::FxHashMap<usize, f64>,
    ) -> SimResult<(Vec<f64>, usize)> {
        let dim = topo.soa.mna_dim;
        let node_ic = |node: usize| -> f64 {
            if node == 0 {
                0.0
            } else {
                initial_conditions.get(&node).copied().unwrap_or(0.0)
            }
        };
        let h0 = 1e-9 * hmax;
        topo.soa.is_transient = true;
        topo.soa.transient_g_scale = 1.0 / h0;
        let mut vc0 = vec![0.0_f64; topo.soa.cap_names.len()];
        for (i, v0) in vc0.iter_mut().enumerate() {
            let ic = topo.soa.cap_ic[i];
            *v0 = if ic.is_nan() {
                node_ic(topo.soa.cap_n_pos[i]) - node_ic(topo.soa.cap_n_neg[i])
            } else {
                ic
            };
            let g = topo.soa.cap_capacitance[i] / h0;
            topo.soa.cap_geq[i] = g;
            topo.soa.cap_ieq[i] = -g * *v0;
        }
        let mut il0 = vec![0.0_f64; topo.soa.ind_names.len()];
        for (i, i0) in il0.iter_mut().enumerate() {
            let ic = topo.soa.ind_ic[i];
            *i0 = if ic.is_nan() { 0.0 } else { ic };
            let r = topo.soa.ind_inductance[i] / h0;
            topo.soa.ind_req[i] = r;
            topo.soa.ind_veq[i] = -r * *i0;
        }
        for k in 0..topo.soa.ext.mutual.len() {
            let mu = &topo.soa.ext.mutual[k];
            let (a, b, m) = (mu.ind_a, mu.ind_b, mu.m);
            topo.soa.ind_veq[a] -= m / h0 * il0[b];
            topo.soa.ind_veq[b] -= m / h0 * il0[a];
        }

        let mut x = vec![0.0_f64; dim];
        for (&node, &v) in initial_conditions {
            if node > 0 && node - 1 < dim {
                x[node - 1] = v;
            }
        }
        // junction and gate charges hold the voltages of the initial conditions like stiff capacitors
        let vt = topo.soa.temp_vt;
        topo.soa.ext.start_charges(&x, vt)?;
        topo.soa.ext.set_charge_history(-1.0 / h0, 0.0, false);
        NonlinearSolver::sync_device_voltages(topo, &x);
        linear_solver.invalidate_factorization();
        let (iters, _) = nonlinear_solver
            .solve_in_place(topo, backend, linear_solver, &mut x)
            .map_err(|e| SimError::TransientFailure {
                time: 0.0,
                reason: format!(
                    "the `uic` start point (initial conditions imposed) did not converge: {e}"
                ),
            })?;
        NonlinearSolver::ensure_finite(&x)?;

        for (i, &vc) in vc0.iter().enumerate() {
            let vp = DeviceSoaBuffer::node_voltage(&x, topo.soa.cap_n_pos[i]);
            let vn = DeviceSoaBuffer::node_voltage(&x, topo.soa.cap_n_neg[i]);
            topo.soa.cap_v_prev[i] = vc;
            topo.soa.cap_v_prev2[i] = vc;
            topo.soa.cap_i_prev[i] = topo.soa.cap_geq[i] * (vp - vn - vc);
        }
        for (i, &il) in il0.iter().enumerate() {
            let vp = DeviceSoaBuffer::node_voltage(&x, topo.soa.ind_n_pos[i]);
            let vn = DeviceSoaBuffer::node_voltage(&x, topo.soa.ind_n_neg[i]);
            topo.soa.ind_i_prev[i] = il;
            topo.soa.ind_i_prev2[i] = il;
            topo.soa.ind_v_prev[i] = vp - vn;
        }
        topo.soa.ext.start_charges(&x, vt)?;
        topo.soa.is_transient = false;
        Ok((x, iters))
    }

    /// Whether a source value jumps at `t` (its limits from both sides differ): rows between `t` and the next
    /// step must then not be interpolated through the pre-jump solution.
    ///
    /// A steep but continuous edge also differs across `t +- e` (by `2 e` times its slope, far above any absolute
    /// floor near 0 V), so a jump must in addition not grow when the interval doubles.
    fn sources_jump_at(soa: &DeviceSoaBuffer, t: f64, teps: f64) -> bool {
        // `t +- teps` must be distinct from `t` in floating point
        let e = teps.max(4.0 * f64::EPSILON * t.abs());
        soa.vsrc_waveforms
            .iter()
            .chain(soa.isrc_waveforms.iter())
            .any(|w| {
                let (l, r) = (w.evaluate_at(t - e), w.evaluate_at(t + e));
                let d1 = (r - l).abs();
                let d2 = (w.evaluate_at(t + 2.0 * e) - w.evaluate_at(t - 2.0 * e)).abs();
                d1 > 1e-6 * l.abs().max(r.abs()) + 1e-15 && d2 < 1.5 * d1
            })
    }

    /// The earliest source (or transmission-line-delayed source) breakpoint after `t` and before `tstop`.
    fn next_source_breakpoint(soa: &DeviceSoaBuffer, t: f64, teps: f64, tstop: f64) -> Option<f64> {
        let mut best = soa
            .vsrc_waveforms
            .iter()
            .chain(soa.isrc_waveforms.iter())
            .filter_map(|w| w.next_breakpoint(t + teps))
            .filter(|&bp| bp < tstop - teps)
            .fold(None, |acc: Option<f64>, bp| {
                Some(acc.map_or(bp, |a| a.min(bp)))
            });

        // Propagate delayed arrival breakpoints `bp_src + k * td` for transmission lines (`T` / `O`).
        let delays = soa.ext.tline_delays();
        if !delays.is_empty() {
            for &td in &delays {
                for k in 1..=16usize {
                    let shift = (k as f64) * td;
                    if shift >= tstop {
                        break;
                    }
                    let q_t = (t - shift).max(-teps * 2.0);
                    for w in soa.vsrc_waveforms.iter().chain(soa.isrc_waveforms.iter()) {
                        // Also include `t = 0` start corners shifted by `k * td`
                        if t + teps < shift && shift < tstop - teps {
                            best = Some(best.map_or(shift, |a| a.min(shift)));
                        }
                        if let Some(bp_orig) = w.next_breakpoint(q_t + teps) {
                            let bp_del = bp_orig + shift;
                            if bp_del > t + teps && bp_del < tstop - teps {
                                best = Some(best.map_or(bp_del, |a| a.min(bp_del)));
                            }
                        }
                    }
                }
            }
        }
        best
    }

    /// Solves a linear circuit whose matrix (and LU factors) did not change: only the source values and the
    /// companion history currents are new.
    fn solve_linear_cached(
        &mut self,
        topo: &mut CompiledTopology,
        linear_solver: &mut AdaptiveSparseSolver,
        x: &mut [f64],
    ) -> SimResult<()> {
        let soa = &mut topo.soa;
        for (i, &val) in soa.vsrc_values.iter().enumerate() {
            soa.rhs_buf[soa.vsrc_rhs_buf_idx[i] as usize] = val;
        }
        for (i, &val) in soa.isrc_values.iter().enumerate() {
            soa.rhs_buf[soa.isrc_rhs_buf_idx[i] as usize] = val;
        }
        for i in 0..soa.cap_names.len() {
            soa.rhs_buf[soa.cap_rhs_buf_idx[i] as usize] = soa.cap_ieq[i];
        }
        for i in 0..soa.ind_names.len() {
            soa.rhs_buf[soa.ind_rhs_buf_idx[i] as usize] = soa.ind_veq[i];
        }
        if !soa.ext.tlines.is_empty() {
            let t_now = soa.transient_time;
            soa.ext
                .evaluate_tlines(true, t_now, &mut soa.cond_buf, &mut soa.rhs_buf);
        }
        // Assemble only the RHS vector (zero matrix work)
        soa.dynamic_gather_table
            .gather_rhs(&soa.rhs_buf, &mut self.rhs_scratch);
        linear_solver.solve_cached(&self.rhs_scratch, x)
    }

    /// Largest ratio `LTE estimate / tolerance` over all capacitor voltages and inductor currents for the step
    /// to `t_new` that produced `x` (`0.0` when the history since the last restart is too short to tell).
    ///
    /// The third derivative is the third divided difference of `y_{n+1}, y_n, y_{n-1}, y_{n-2}` (`y''' ~ 6 DD3`,
    /// variable steps allowed); the LTE is `h^3 |y'''| / 12` for the trapezoid, `2 h^3 |y'''| / 9` for BDF-2
    /// and `h^2 |y''| / 2` for backward Euler (`y'' ~ 2 DD2`). The tolerance is
    /// `trtol * (reltol * max(|y_n|, |y_{n+1}|) + floor)` (see the body for the floors).
    #[allow(clippy::too_many_arguments)]
    fn lte_ratio(
        &self,
        topo: &CompiledTopology,
        x: &[f64],
        method: IntegrationMethod,
        h: f64,
        t_new: f64,
        t_hist: &[f64; 3],
        n_hist: usize,
    ) -> f64 {
        let o = &self.options;
        let soa = &topo.soa;
        let [t0, t1, t2] = *t_hist;
        let (coef, needs) = match method {
            IntegrationMethod::Trapezoidal => (0.5 * h * h * h, 3),
            IntegrationMethod::Bdf2 => (4.0 / 3.0 * h * h * h, 3),
            IntegrationMethod::Bdf1 => (h * h, 2),
        };
        if n_hist < needs {
            return 0.0;
        }
        // divided-difference weights of y_{n+1}, y_n, y_{n-1}, y_{n-2}
        let w: [f64; 4] = if needs == 3 {
            let tn = [t_new, t0, t1, t2];
            let mut w = [0.0; 4];
            for j in 0..4 {
                let mut d = 1.0;
                for k in 0..4 {
                    if k != j {
                        d *= tn[j] - tn[k];
                    }
                }
                w[j] = 1.0 / d;
            }
            w
        } else {
            let tn = [t_new, t0, t1];
            let mut w = [0.0; 4];
            for j in 0..3 {
                let mut d = 1.0;
                for k in 0..3 {
                    if k != j {
                        d *= tn[j] - tn[k];
                    }
                }
                w[j] = 1.0 / d;
            }
            w
        };
        if !w.iter().all(|v| v.is_finite()) {
            return 0.0;
        }
        // Error per step of every capacitor voltage and inductor current against `reltol * |y| + floor`. The floor
        // of a voltage is `vntol`; that of a current is `vntol` carried to the current domain by the circuit's own
        // scale (largest inductor current / largest node voltage), i.e. the current error that would move a node
        // by `vntol`, and never below `abstol`.
        let n_nodes = soa.num_nodes.min(x.len());
        let v_scale = x[..n_nodes].iter().fold(0.0_f64, |m, v| m.max(v.abs()));
        let i_scale = soa
            .ind_branch_idx
            .iter()
            .fold(0.0_f64, |m, &b| m.max(x[b].abs()));
        let i_floor = if v_scale > 0.0 {
            (o.vntol * i_scale / v_scale).max(o.abstol)
        } else {
            o.abstol
        };
        let mut r = 0.0_f64;
        let mut check = |floor: f64, y: f64, y0: f64, y1: f64, y2: f64| {
            let dd = w[0] * y + w[1] * y0 + w[2] * y1 + w[3] * y2;
            let tol = o.trtol * (o.reltol * y.abs().max(y0.abs()) + floor);
            r = r.max(coef * dd.abs() / tol);
        };
        for i in 0..soa.cap_names.len() {
            let vp = DeviceSoaBuffer::node_voltage(x, soa.cap_n_pos[i]);
            let vn = DeviceSoaBuffer::node_voltage(x, soa.cap_n_neg[i]);
            check(
                o.vntol,
                vp - vn,
                soa.cap_v_prev[i],
                soa.cap_v_prev2[i],
                self.cap_v_prev3[i],
            );
        }
        for i in 0..soa.ind_names.len() {
            check(
                i_floor,
                x[soa.ind_branch_idx[i]],
                soa.ind_i_prev[i],
                soa.ind_i_prev2[i],
                self.ind_i_prev3[i],
            );
        }
        for series in &soa.rf_series {
            let [a, b, c] = series.history;
            check(
                if series.inductive { i_floor } else { o.vntol },
                series.state(soa, x).0,
                a,
                b,
                c,
            );
        }
        // junction and gate charges: the voltage floor carried to charge by the branch capacitance
        soa.ext
            .for_each_builtin_charge(x, soa.temp_vt, |q, q0, q1, q2, c| {
                check(o.vntol * c, q, q0, q1, q2)
            });
        soa.ext.for_each_osdi_charge(|q, q0, q1, q2, c| {
            check(o.chgtol.max(o.vntol * c), q, q0, q1, q2)
        });
        r
    }

    /// Stamps the companion models of `method` for a step `h` after a step `h_prev`; returns the factor of
    /// `C` (and `L`) in the companion conductance (resistance), which identifies the matrix of a linear circuit.
    ///
    /// Variable-step BDF-2 with `w = h / h_prev`:
    /// `y'_{n+1} = [(1 + 2w) / (1 + w) y_{n+1} - (1 + w) y_n + w^2 / (1 + w) y_{n-1}] / h`.
    #[inline]
    fn update_companion(
        topo: &mut CompiledTopology,
        method: IntegrationMethod,
        h: f64,
        h_prev: f64,
    ) -> f64 {
        let (a0, a1, a2, uses_rate) = match method {
            IntegrationMethod::Bdf1 => (1.0 / h, -1.0 / h, 0.0, false),
            IntegrationMethod::Trapezoidal => (2.0 / h, -2.0 / h, 0.0, true),
            IntegrationMethod::Bdf2 => {
                if h_prev > 0.0 {
                    let w = h / h_prev;
                    (
                        (1.0 + 2.0 * w) / ((1.0 + w) * h),
                        -(1.0 + w) / h,
                        w * w / ((1.0 + w) * h),
                        false,
                    )
                } else {
                    (1.0 / h, -1.0 / h, 0.0, false)
                }
            }
        };
        topo.soa.transient_g_scale = a0;
        let soa = &mut topo.soa;
        for i in 0..soa.cap_names.len() {
            let c = soa.cap_capacitance[i];
            let mut hist = c * (a1 * soa.cap_v_prev[i] + a2 * soa.cap_v_prev2[i]);
            if uses_rate {
                hist -= soa.cap_i_prev[i];
            }
            soa.cap_geq[i] = c * a0;
            soa.cap_ieq[i] = hist;
        }
        for i in 0..soa.ind_names.len() {
            let l = soa.ind_inductance[i];
            let mut hist = l * (a1 * soa.ind_i_prev[i] + a2 * soa.ind_i_prev2[i]);
            if uses_rate {
                hist -= soa.ind_v_prev[i];
            }
            soa.ind_req[i] = l * a0;
            soa.ind_veq[i] = hist;
        }
        // coupled inductors: the flux of each winding includes `M` times the current of the other
        for mu in &soa.ext.mutual {
            let (a, b, m) = (mu.ind_a, mu.ind_b, mu.m);
            soa.ind_veq[a] += m * (a1 * soa.ind_i_prev[b] + a2 * soa.ind_i_prev2[b]);
            soa.ind_veq[b] += m * (a1 * soa.ind_i_prev[a] + a2 * soa.ind_i_prev2[a]);
        }
        for series in &soa.rf_series {
            let (r, h) = series.companion(a0, a1, a2, uses_rate);
            soa.cond_buf[series.cond] = r;
            soa.rhs_buf[series.rhs] = h;
        }
        soa.ext.set_charge_history(a1, a2, uses_rate);
        a0
    }

    #[inline]
    fn commit_reactive_history(topo: &mut CompiledTopology, t: f64, x: &[f64]) {
        for i in 0..topo.soa.cap_names.len() {
            let vp = DeviceSoaBuffer::node_voltage(x, topo.soa.cap_n_pos[i]);
            let vn = DeviceSoaBuffer::node_voltage(x, topo.soa.cap_n_neg[i]);
            let vc = vp - vn;
            let ic = topo.soa.cap_geq[i].mul_add(vc, topo.soa.cap_ieq[i]);
            topo.soa.cap_v_prev2[i] = topo.soa.cap_v_prev[i];
            topo.soa.cap_v_prev[i] = vc;
            topo.soa.cap_i_prev[i] = ic;
        }
        for i in 0..topo.soa.ind_names.len() {
            let br = topo.soa.ind_branch_idx[i];
            let il = x[br];
            let vp = DeviceSoaBuffer::node_voltage(x, topo.soa.ind_n_pos[i]);
            let vn = DeviceSoaBuffer::node_voltage(x, topo.soa.ind_n_neg[i]);
            let vl = vp - vn;
            topo.soa.ind_i_prev2[i] = topo.soa.ind_i_prev[i];
            topo.soa.ind_i_prev[i] = il;
            topo.soa.ind_v_prev[i] = vl;
        }
        let (a0, vt) = (topo.soa.transient_g_scale, topo.soa.temp_vt);
        for k in 0..topo.soa.rf_series.len() {
            let (value, rate) = topo.soa.rf_series[k].state(&topo.soa, x);
            let series = &mut topo.soa.rf_series[k];
            series.history.rotate_right(1);
            series.history[0] = value;
            series.rate = rate;
        }
        topo.soa.ext.commit_sampled_charges(x, a0, vt);
        topo.soa.ext.commit_tlines(t, x);
    }
}

/// Handle to a 1-based MNA circuit node (`0` denotes ground).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct NodeHandle(pub usize);

/// Handle to a compiled resistor in `DeviceSoaBuffer` for zero-overhead D2A bridge updates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ResistorHandle(pub usize);

/// Handle to a compiled independent voltage source in `DeviceSoaBuffer`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct VsrcHandle(pub usize);

/// Summary of a tentative transient step computed by [`TransientSession::propose_step`] or
/// [`TransientSession::step_to_exact`]. Accepted state and [`TranSink`] remain untouched until
/// [`TransientSession::accept_trial`] is called.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TrialStep {
    pub t_prev_s: f64,
    pub t_next_s: f64,
    pub h_s: f64,
    pub lands_on_barrier: bool,
    pub lte_ratio: f64,
    pub nr_iterations: usize,
}

struct PendingTrial {
    t_new: f64,
    h: f64,
    lands: bool,
    lands_on_barrier: bool,
    stop_is_bp: bool,
    lte_ratio: f64,
    order: i32,
}

/// Persistent, lock-step transient integration session for mixed-signal co-simulation.
///
/// Unlike [`TransientSolver::solve_transient_spec_into`], `TransientSession` keeps the compiled
/// topology, LU factor cache, reactive device history, and OSDI committed state alive across
/// barrier-bounded steps with explicit trial/accept/reject semantics:
///
/// 1. [`Self::propose_step`] or [`Self::step_to_exact`] solves into a tentative trial vector
///    without modifying accepted state, reactive histories, committed OSDI state, or [`TranSink`].
/// 2. [`Self::sample_trial`] inspects trial node voltages (e.g., for A2D crossing detection).
/// 3. [`Self::reject_trial`] cleanly rolls back OSDI limiter/instance state, hysteretic switches,
///    and diode limiters to the last accepted step so crossing bisection re-integrates identically.
/// 4. [`Self::accept_trial`] commits reactive histories, snapshots OSDI state, and emits any
///    crossed output-grid rows to [`TranSink`] strictly after acceptance.
pub struct TransientSession<'a> {
    solver: &'a mut TransientSolver,
    topo: &'a mut CompiledTopology,
    backend: &'a dyn ComputeBackend,
    linear_solver: &'a mut AdaptiveSparseSolver,
    nonlinear_solver: &'a mut NonlinearSolver,
    sink: Option<&'a mut dyn TranSink>,
    saved_waveforms: Option<(Vec<SourceWaveform>, Vec<SourceWaveform>)>,
    tstart: f64,
    tstop: f64,
    hmax: f64,
    teps: f64,
    hmin: f64,
    point_cap: u64,
    step_budget: u64,
    dim: usize,
    is_linear: bool,
    has_reactive: bool,
    quantized: bool,
    land_rows: bool,
    grid: OutputGrid,
    n_rows: usize,
    last_row_t: Option<f64>,
    row_buf: Vec<f64>,
    x_trial: Vec<f64>,
    x_acc: Vec<f64>,
    x_acc_prev: Vec<f64>,
    x_acc_prev2: Vec<f64>,
    t: f64,
    t_hist: [f64; 3],
    n_hist: usize,
    stage: Stage,
    h_next: f64,
    fast_edge: bool,
    jump_restart: bool,
    last_bp: f64,
    next_src_bp: Option<f64>,
    factored_scale: Option<f64>,
    factor_cache: FactorCache,
    pending_trial: Option<PendingTrial>,
    total_nr_iterations: usize,
    lu_factorizations: usize,
    accepted_steps: usize,
    rejected_steps: usize,
    finished: bool,
}

impl<'a> TransientSession<'a> {
    /// Initializes a persistent transient session at `t = 0.0` (solving `.op` or `uic`),
    /// snapshotting committed OSDI/switch states and preparing transient LU pivots.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        solver: &'a mut TransientSolver,
        topo: &'a mut CompiledTopology,
        backend: &'a dyn ComputeBackend,
        linear_solver: &'a mut AdaptiveSparseSolver,
        nonlinear_solver: &'a mut NonlinearSolver,
        spec: &TranSpec,
        initial_conditions: &rustc_hash::FxHashMap<usize, f64>,
        mut sink: Option<&'a mut dyn TranSink>,
    ) -> SimResult<Self> {
        solver.check_touchstone(topo)?;
        let TranSpec {
            tstep,
            tstop,
            tstart,
            tmax,
            uic,
        } = *spec;
        if !(tstep.is_finite() && tstop.is_finite()) {
            return Err(SimError::TransientFailure {
                time: 0.0,
                reason: format!(
                    "tstep and tstop must be finite (tstep = {tstep}, tstop = {tstop})"
                ),
            });
        }
        if tstep <= 0.0 || tstop <= 0.0 {
            return Err(SimError::TransientFailure {
                time: 0.0,
                reason: "tstep and tstop must be positive".to_string(),
            });
        }
        let tstart = if tstart.is_finite() && tstart > 0.0 {
            tstart
        } else {
            0.0
        };
        if tstart >= tstop {
            return Err(SimError::TransientFailure {
                time: 0.0,
                reason: format!("tstart ({tstart:e}) must be smaller than tstop ({tstop:e})"),
            });
        }

        let dim = topo.soa.mna_dim;
        solver.rhs_scratch.resize(dim, 0.0);

        let est_points = ((tstop - tstart) / tstep).ceil() + 2.0;
        solver
            .limits
            .check_points("transient_points", est_points, dim)?;
        let point_cap = solver.limits.point_cap(dim);
        let step_budget = (64.0 * est_points).max(4_000_000.0) as u64;

        let timed = topo
            .soa
            .vsrc_waveforms
            .iter()
            .chain(topo.soa.isrc_waveforms.iter())
            .any(|w| !matches!(w, SourceWaveform::Dc(_)));
        let saved_waveforms = timed.then(|| {
            (
                topo.soa.vsrc_waveforms.clone(),
                topo.soa.isrc_waveforms.clone(),
            )
        });
        if timed {
            for w in topo
                .soa
                .vsrc_waveforms
                .iter_mut()
                .chain(topo.soa.isrc_waveforms.iter_mut())
            {
                w.resolve_defaults(tstep, tstop);
            }
        }

        let mut hmax = tmax
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or_else(|| tstep.min((tstop - tstart) / 50.0));
        if let Some(min_td) = topo.soa.ext.min_tline_delay() {
            hmax = hmax.min(0.5 * min_td);
        }
        let teps = 1e-9 * hmax;
        // Allow sub-femtosecond bisection localization even when `hmax` is large.
        let hmin = (1e-12 * hmax).min(1e-16);

        topo.soa.update_sources_at_time(Some(0.0));
        let start_res = if uic {
            solver.uic_start(
                topo,
                backend,
                linear_solver,
                nonlinear_solver,
                hmax,
                initial_conditions,
            )
        } else {
            solver.op_start(
                topo,
                backend,
                linear_solver,
                nonlinear_solver,
                initial_conditions,
            )
        };
        let (x, start_iters) = match start_res {
            Ok(v) => v,
            Err(e) => {
                topo.soa.is_transient = false;
                if let Some((v, i)) = saved_waveforms {
                    topo.soa.vsrc_waveforms = v;
                    topo.soa.isrc_waveforms = i;
                }
                return Err(e);
            }
        };

        solver.cap_v_prev3.clear();
        solver.cap_v_prev3.extend_from_slice(&topo.soa.cap_v_prev);
        solver.ind_i_prev3.clear();
        solver.ind_i_prev3.extend_from_slice(&topo.soa.ind_i_prev);

        let mut grid = OutputGrid::new(tstep, tstop, tstart);
        if let Some(s) = sink.as_deref_mut() {
            s.begin(
                (!solver.options.internal_points).then_some(grid.remaining()),
                dim,
            )?;
        }
        let mut n_rows = 0usize;
        let mut last_row_t: Option<f64> = None;
        if grid.peek() == Some(0.0) {
            if let Some(s) = sink.as_deref_mut() {
                s.row(0.0, &x)?;
            }
            n_rows += 1;
            last_row_t = Some(0.0);
            grid.advance();
        }

        topo.soa.is_transient = true;
        linear_solver.invalidate_factorization();

        let mut h_next = RESTART_FRACTION * hmax;
        if !topo.soa.cap_names.is_empty()
            || !topo.soa.ind_names.is_empty()
            || !topo.soa.rf_series.is_empty()
            || topo.soa.ext.has_tlines()
        {
            TransientSolver::update_companion(topo, IntegrationMethod::Bdf1, h_next, 0.0);
            backend.evaluate_devices(&mut topo.soa, &x)?;
            backend.stamp_jacobian(&topo.soa, &mut topo.jacobian, &mut solver.rhs_scratch)?;
            linear_solver.refresh_for_transient(&topo.jacobian);
            linear_solver.invalidate_factorization();
            topo.soa.ext.restore_committed_state();
        }

        let is_linear = topo.soa.is_linear() && topo.soa.ext.ltra.is_empty();
        let has_reactive = !topo.soa.cap_names.is_empty()
            || !topo.soa.ind_names.is_empty()
            || topo.soa.ext.stores_charge()
            || !topo.soa.rf_series.is_empty()
            || topo.soa.ext.has_tlines();
        let quantized = is_linear && has_reactive;
        let land_rows = !is_linear || !has_reactive;
        let next_src_bp = TransientSolver::next_source_breakpoint(&topo.soa, 0.0, teps, tstop);
        let start_jump = uic || TransientSolver::sources_jump_at(&topo.soa, 0.0, teps);
        let (h1, fast_edge) = restart_step(
            hmax,
            start_jump,
            f64::INFINITY,
            next_src_bp.unwrap_or(f64::INFINITY),
        );
        h_next = h1;
        if let Some(bp) = next_src_bp {
            h_next = h_next.min(0.25 * bp).max(hmin);
            if quantized {
                h_next = quantize_step(h_next, hmax).max(hmin);
            }
        }

        let x_acc = x.clone();
        let x_acc_prev = x.clone();
        let x_acc_prev2 = x.clone();

        Ok(Self {
            solver,
            topo,
            backend,
            linear_solver,
            nonlinear_solver,
            sink,
            saved_waveforms,
            tstart,
            tstop,
            hmax,
            teps,
            hmin,
            point_cap,
            step_budget,
            dim,
            is_linear,
            has_reactive,
            quantized,
            land_rows,
            grid,
            n_rows,
            last_row_t,
            row_buf: Vec::with_capacity(dim),
            x_trial: x,
            x_acc,
            x_acc_prev,
            x_acc_prev2,
            t: 0.0,
            t_hist: [0.0; 3],
            n_hist: 1,
            stage: Stage::Startup,
            h_next,
            fast_edge,
            jump_restart: false,
            last_bp: 0.0,
            next_src_bp,
            factored_scale: None,
            factor_cache: FactorCache::default(),
            pending_trial: None,
            total_nr_iterations: start_iters,
            lu_factorizations: 1,
            accepted_steps: 0,
            rejected_steps: 0,
            finished: false,
        })
    }

    pub(crate) fn checkpoint(&self) -> CompiledTopology {
        self.topo.clone()
    }

    /// Each shooting sensitivity starts from the same committed device
    /// checkpoint. Recompute charges, including all OSDI internal nodes,
    /// for the perturbed initial state before restarting the integrator.
    pub(crate) fn restart_period(
        &mut self,
        base: &CompiledTopology,
        t: f64,
        x: &[f64],
    ) -> SimResult<()> {
        *self.topo = base.clone();
        let s = &mut self.topo.soa;
        s.ext.restore_committed_state();
        s.update_sources_at_time(Some(t));
        let lines = std::mem::take(&mut s.ext.tlines);
        let lossy = std::mem::take(&mut s.ext.ltra);
        TransientSolver::initialize_history(self.topo, x)?;
        self.topo.soa.ext.tlines = lines;
        self.topo.soa.ext.ltra = lossy;
        self.solver
            .cap_v_prev3
            .copy_from_slice(&self.topo.soa.cap_v_prev);
        self.solver
            .ind_i_prev3
            .copy_from_slice(&self.topo.soa.ind_i_prev);
        NonlinearSolver::sync_device_voltages(self.topo, x);
        self.t = t;
        self.t_hist = [t; 3];
        self.n_hist = 1;
        self.x_trial.copy_from_slice(x);
        self.x_acc.copy_from_slice(x);
        self.x_acc_prev.copy_from_slice(x);
        self.x_acc_prev2.copy_from_slice(x);
        self.stage = Stage::Startup;
        self.fast_edge = false;
        self.jump_restart = false;
        self.h_next = self.hmax * RESTART_FRACTION;
        self.last_bp = t;
        self.next_src_bp =
            TransientSolver::next_source_breakpoint(&self.topo.soa, t, self.teps, self.tstop);
        self.grid = OutputGrid::new(self.tstop, self.tstop, 0.);
        self.grid.advance();
        self.n_rows = 0;
        self.last_row_t = None;
        self.factored_scale = None;
        self.factor_cache.clear();
        self.linear_solver.invalidate_factorization();
        self.accepted_steps = 0;
        self.rejected_steps = 0;
        Ok(())
    }

    /// Resolves a circuit node name (case-insensitive) to a [`NodeHandle`].
    pub fn bind_node(&self, name: &str) -> Option<NodeHandle> {
        self.topo.soa.find_node(name).map(NodeHandle)
    }

    /// Resolves a compiled resistor name (case-insensitive) to a [`ResistorHandle`].
    pub fn bind_resistor(&self, name: &str) -> Option<ResistorHandle> {
        self.topo.soa.find_resistor(name).map(ResistorHandle)
    }

    /// Resolves a compiled independent voltage source name (case-insensitive) to a [`VsrcHandle`].
    pub fn bind_vsrc(&self, name: &str) -> Option<VsrcHandle> {
        self.topo.soa.find_vsrc(name).map(VsrcHandle)
    }

    /// Returns circuit node names indexed by 1-based MNA node ID (`[0]` is ground).
    pub fn node_names(&self) -> &[String] {
        &self.topo.soa.node_names
    }

    /// Returns independent voltage source names aligned with [`Self::vsrc_branch_idx`].
    pub fn vsrc_names(&self) -> &[String] {
        &self.topo.soa.vsrc_names
    }

    /// Returns MNA branch-current unknown indices for each independent voltage source.
    pub fn vsrc_branch_idx(&self) -> &[usize] {
        &self.topo.soa.vsrc_branch_idx
    }

    /// Returns the MNA system dimension.
    pub fn mna_dim(&self) -> usize {
        self.dim
    }

    /// Returns the current accepted simulation time in seconds.
    pub fn time_s(&self) -> f64 {
        self.t
    }

    /// Returns the current accepted simulation time rounded to integer femtoseconds.
    pub fn time_fs(&self) -> u64 {
        (self.t * 1e15).round().max(0.0) as u64
    }

    /// Returns the configured transient stop time in seconds.
    pub fn tstop_s(&self) -> f64 {
        self.tstop
    }

    /// Returns the next proposed internal step size in seconds.
    pub fn h_next_s(&self) -> f64 {
        self.h_next
    }

    /// Returns the earliest internal source/transmission-line breakpoint strictly after [`Self::time_s`].
    pub fn next_breakpoint_s(&self) -> Option<f64> {
        self.next_src_bp
    }

    /// Returns `true` if a tentative trial step is pending acceptance or rejection.
    pub fn has_pending_trial(&self) -> bool {
        self.pending_trial.is_some()
    }

    /// Samples the last accepted voltage of `node`.
    pub fn sample_accepted(&self, node: NodeHandle) -> f64 {
        DeviceSoaBuffer::node_voltage(&self.x_acc, node.0)
    }

    /// Returns the full last accepted MNA solution vector.
    pub fn accepted_solution(&self) -> &[f64] {
        &self.x_acc
    }

    /// Samples the tentative trial voltage of `node`, or `None` if no trial step is pending.
    pub fn sample_trial(&self, node: NodeHandle) -> Option<f64> {
        self.pending_trial
            .as_ref()
            .map(|_| DeviceSoaBuffer::node_voltage(&self.x_trial, node.0))
    }

    /// Returns the full tentative trial MNA solution vector, or `None` if no trial step is pending.
    pub fn trial_solution(&self) -> Option<&[f64]> {
        self.pending_trial.as_ref().map(|_| self.x_trial.as_slice())
    }

    /// Returns current session counters.
    pub fn stats(&self) -> TranStats {
        TranStats {
            rows: self.n_rows,
            total_nr_iterations: self.total_nr_iterations,
            lu_factorizations: self.lu_factorizations,
            accepted_steps: self.accepted_steps,
            rejected_steps: self.rejected_steps,
        }
    }

    /// Updates a dynamic bridge resistor's conductance (`S`) at an accepted state and invalidates
    /// cached LU factorizations whenever the conductance changes.
    pub fn set_bridge_conductance(
        &mut self,
        handle: ResistorHandle,
        g_siemens: f64,
    ) -> SimResult<()> {
        if self.pending_trial.is_some() {
            return Err(SimError::TransientFailure {
                time: self.t,
                reason: "cannot mutate bridge conductance while a trial step is pending"
                    .to_string(),
            });
        }
        if self
            .topo
            .soa
            .set_resistor_conductance(handle.0, g_siemens)?
        {
            self.factored_scale = None;
            self.factor_cache.clear();
            self.linear_solver.invalidate_factorization();
        }
        Ok(())
    }

    /// Updates an independent voltage source's instantaneous DC value (`V`) at an accepted state.
    pub fn set_vsrc_value(&mut self, handle: VsrcHandle, voltage: f64) -> SimResult<()> {
        if self.pending_trial.is_some() {
            return Err(SimError::TransientFailure {
                time: self.t,
                reason: "cannot mutate voltage source while a trial step is pending".to_string(),
            });
        }
        self.topo.soa.set_vsrc_instant_value(handle.0, voltage)
    }

    /// Notifies the integrator of an external boundary discontinuity (e.g., a D2A ramp corner or
    /// value jump) at the current accepted time, restarting integration order cleanly to prevent
    /// trapezoidal ringing.
    pub fn notify_external_breakpoint(
        &mut self,
        jump: bool,
        next_segment_s: Option<f64>,
    ) -> SimResult<()> {
        if self.pending_trial.is_some() {
            return Err(SimError::TransientFailure {
                time: self.t,
                reason: "cannot signal external breakpoint while a trial step is pending"
                    .to_string(),
            });
        }
        self.jump_restart = jump;
        let dt_since_bp = self.t - self.last_bp;
        let prev_seg = if dt_since_bp > self.teps {
            dt_since_bp
        } else {
            f64::INFINITY
        };
        let next_seg = next_segment_s
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(f64::INFINITY);
        let (mut h1, fast) = restart_step(self.hmax, jump, prev_seg, next_seg);
        self.fast_edge = fast;
        self.last_bp = self.t;
        if next_seg.is_finite() {
            h1 = h1.min(0.25 * next_seg);
        }
        let h_floor = (1e-4 * self.hmax).min(0.25 * next_seg).max(1e-13);
        h1 = h1.max(h_floor);
        if self.quantized {
            h1 = quantize_step(h1, self.hmax);
        }
        self.h_next = h1.max(self.hmin);
        self.stage = Stage::Startup;
        self.n_hist = 1;
        Ok(())
    }

    /// Fast-path integration directly up to `barrier_s` when the caller has no active A2D/Bidir
    /// threshold monitors requiring per-step trial inspection.
    pub fn advance_to_barrier(&mut self, barrier_s: f64) -> SimResult<()> {
        let target = barrier_s.min(self.tstop);
        let sliver = (self.hmin * 100.0).max(5.0e-16);
        while self.t < target - sliver {
            let _ = self.propose_step(target)?;
            self.accept_trial()?;
        }
        Ok(())
    }

    #[inline]
    fn current_step_method(&self) -> IntegrationMethod {
        match (self.stage, self.solver.options.method) {
            (_, IntegrationMethod::Bdf1) | (Stage::Startup | Stage::Damping, _) => {
                IntegrationMethod::Bdf1
            }
            (Stage::Second, _) => IntegrationMethod::Bdf2,
            (Stage::Running, m) => m,
        }
    }

    #[inline]
    fn solve_trial_point(
        &mut self,
        step_method: IntegrationMethod,
        h: f64,
        h_prev: f64,
        t_src: f64,
    ) -> SimResult<usize> {
        self.topo.soa.update_sources_at_time(Some(t_src));
        let g_scale = TransientSolver::update_companion(self.topo, step_method, h, h_prev);

        if self.is_linear
            && self
                .factored_scale
                .is_some_and(|g| (g - g_scale).abs() <= 1e-9 * g_scale)
            && self.linear_solver.has_valid_factorization()
        {
            self.solver
                .solve_linear_cached(self.topo, self.linear_solver, &mut self.x_trial)?;
            return Ok(1);
        }
        if self.is_linear && self.factor_cache.restore(self.linear_solver, g_scale) {
            self.factored_scale = Some(g_scale);
            self.solver
                .solve_linear_cached(self.topo, self.linear_solver, &mut self.x_trial)?;
            return Ok(1);
        }

        if self.is_linear {
            self.factor_cache.stash_live(self.linear_solver);
        }
        if self.solver.options.use_predictor
            && !self.is_linear
            && self.stage == Stage::Running
            && self.n_hist >= 2
            && h_prev > 0.0
        {
            let tn = self.t + h;
            let [t0, t1, t2] = self.t_hist;
            if self.n_hist >= 3 {
                let l0 = (tn - t1) * (tn - t2) / ((t0 - t1) * (t0 - t2));
                let l1 = (tn - t0) * (tn - t2) / ((t1 - t0) * (t1 - t2));
                let l2 = (tn - t0) * (tn - t1) / ((t2 - t0) * (t2 - t1));
                for i in 0..self.dim {
                    self.x_trial[i] =
                        l0 * self.x_acc[i] + l1 * self.x_acc_prev[i] + l2 * self.x_acc_prev2[i];
                }
            } else {
                let ratio = (h / h_prev).min(1.0);
                for i in 0..self.dim {
                    self.x_trial[i] = self.x_acc[i] + ratio * (self.x_acc[i] - self.x_acc_prev[i]);
                }
            }
        } else {
            self.x_trial.copy_from_slice(&self.x_acc);
        }

        NonlinearSolver::sync_device_voltages(self.topo, &self.x_acc);
        let res = self
            .nonlinear_solver
            .solve_in_place(
                self.topo,
                self.backend,
                self.linear_solver,
                &mut self.x_trial,
            )
            .map(|(iters, _)| iters);
        if self.is_linear {
            self.factored_scale = res.is_ok().then_some(g_scale);
            if res.is_ok() {
                if let Some(bytes) = self.linear_solver.live_factor_bytes() {
                    self.factor_cache.insert_live(g_scale, bytes);
                }
            }
        }
        if let Ok(iters) = res {
            self.lu_factorizations += iters;
        }
        res
    }

    /// Proposes the next adaptive transient step bounded strictly by `barrier_s` (and internal
    /// source breakpoints / `tstop`). Accepted state and [`TranSink`] remain untouched until
    /// [`Self::accept_trial`] is called.
    #[inline]
    pub fn propose_step(&mut self, barrier_s: f64) -> SimResult<TrialStep> {
        if self.pending_trial.is_some() {
            return Err(SimError::TransientFailure {
                time: self.t,
                reason: "previous trial step must be accepted or rejected before propose_step"
                    .to_string(),
            });
        }
        if !barrier_s.is_finite() {
            return Err(SimError::TransientFailure {
                time: self.t,
                reason: format!("barrier_s must be finite (got {barrier_s})"),
            });
        }
        if (self.accepted_steps + self.rejected_steps) as u64 >= self.step_budget {
            return Err(SimError::ResourceLimit {
                resource: "transient_steps",
                requested: format!(
                    "more than {} internal steps (stopped at t = {:.6e} s)",
                    self.step_budget, self.t
                ),
                limit: format!(
                    "{} steps (64 per output row, at least 4e6)",
                    self.step_budget
                ),
                hint: "the circuit needs far smaller steps than tstep; enlarge tstep or shorten the analysis"
                    .to_string(),
            });
        }

        let barrier = barrier_s.min(self.tstop);
        if barrier <= self.t {
            return Err(SimError::TransientFailure {
                time: self.t,
                reason: format!(
                    "barrier_s ({barrier:.12e}) must exceed current session time ({:.12e})",
                    self.t
                ),
            });
        }

        // Advance past any already-coincident internal breakpoint.
        while let Some(bp) = self.next_src_bp {
            if bp <= self.t + self.teps {
                self.next_src_bp = TransientSolver::next_source_breakpoint(
                    &self.topo.soa,
                    self.t,
                    self.teps,
                    self.tstop,
                );
            } else {
                break;
            }
        }

        let (mut stop, mut stop_is_bp, mut stop_is_barrier) = match self.next_src_bp {
            Some(bp) if bp < barrier - self.teps => (bp, true, false),
            Some(bp) if (bp - barrier).abs() <= self.teps => (barrier, true, true),
            _ => (barrier, false, true),
        };

        let step_method = self.current_step_method();
        let h_prev = self.t_hist[0] - self.t_hist[1];
        let mut h_prop = self.h_next.min(self.hmax).max(self.hmin);
        if step_method == IntegrationMethod::Bdf2 && self.n_hist >= 2 && h_prev > 0.0 {
            h_prop = h_prop.min(2.0 * h_prev);
        }
        if let Some(row) = self.grid.peek() {
            if self.land_rows && row > self.t + self.teps && row < stop - self.teps {
                stop = row;
                stop_is_bp = false;
                stop_is_barrier = false;
            }
        }

        let (mut h, mut lands) = plan_step(stop - self.t, h_prop, 1.25);
        let min_sliver = (self.hmin * 100.0).max(5.0e-16);
        let mut newton_retries = 0usize;
        let mut step_nr_iters = 0usize;

        let (t_new, h_final, r, order) = loop {
            let next_row = self
                .grid
                .peek()
                .filter(|&row| row <= barrier && (barrier - row).abs() >= min_sliver);
            let raw_t_new = step_end(self.t, h, lands, stop, next_row);
            let (t_new, h_eff) = if raw_t_new >= barrier - min_sliver {
                lands = true;
                (barrier, barrier - self.t)
            } else {
                (raw_t_new, h)
            };
            let t_src = if lands && stop_is_bp {
                t_new - self.teps
            } else {
                t_new
            };

            match self.solve_trial_point(step_method, h_eff, h_prev, t_src) {
                Ok(iters) => {
                    self.total_nr_iterations += iters;
                    step_nr_iters += iters;
                    if let Err(SimError::NonFiniteSolution { unknown }) =
                        NonlinearSolver::ensure_finite(&self.x_trial)
                    {
                        self.topo.soa.ext.restore_committed_state();
                        return Err(SimError::TransientFailure {
                            time: t_new,
                            reason: format!(
                                "non-finite value (overflow or NaN) in MNA unknown {unknown}"
                            ),
                        });
                    }
                }
                Err(e @ SimError::OsdiError(_)) => {
                    self.topo.soa.ext.restore_committed_state();
                    return Err(e);
                }
                Err(e) => {
                    newton_retries += 1;
                    self.rejected_steps += 1;
                    self.x_trial.copy_from_slice(&self.x_acc);
                    NonlinearSolver::sync_device_voltages(self.topo, &self.x_acc);
                    self.topo.soa.ext.restore_committed_state();
                    if newton_retries > MAX_NEWTON_RETRIES || h * 0.25 < self.hmin {
                        return Err(SimError::TransientFailure {
                            time: t_new,
                            reason: format!("Step convergence failed after retries: {e}"),
                        });
                    }
                    (h, lands) = plan_step(stop - self.t, h * 0.25, 1.0);
                    continue;
                }
            }

            self.topo
                .soa
                .ext
                .refresh_osdi_charges(&self.x_trial, t_new)?;
            let order = step_method.order();
            let r = if !self.has_reactive || matches!(self.stage, Stage::Startup | Stage::Damping) {
                0.0
            } else {
                self.solver.lte_ratio(
                    self.topo,
                    &self.x_trial,
                    step_method,
                    h_eff,
                    t_new,
                    &self.t_hist,
                    self.n_hist,
                )
            };
            if r > 1.0 && h_eff > self.hmin * 4.0 {
                self.rejected_steps += 1;
                let fit = r.powf(-1.0 / f64::from(order + 1));
                let shrink = (SAFETY * fit).clamp(MIN_SHRINK, SAFETY);
                let mut h_try = (h_eff * shrink).max(self.hmin);
                if self.quantized {
                    h_try = quantize_step(h_try, self.hmax).max(self.hmin);
                }
                (h, lands) = plan_step(stop - self.t, h_try, 1.0);
                self.x_trial.copy_from_slice(&self.x_acc);
                NonlinearSolver::sync_device_voltages(self.topo, &self.x_acc);
                self.topo.soa.ext.restore_committed_state();
                continue;
            }
            break (t_new, h_eff, r, order);
        };

        let lands_on_barrier = lands && stop_is_barrier && t_new < self.tstop - self.teps;
        self.pending_trial = Some(PendingTrial {
            t_new,
            h: h_final,
            lands,
            lands_on_barrier,
            stop_is_bp,
            lte_ratio: r,
            order,
        });
        Ok(TrialStep {
            t_prev_s: self.t,
            t_next_s: t_new,
            h_s: h_final,
            lands_on_barrier,
            lte_ratio: r,
            nr_iterations: step_nr_iters,
        })
    }

    /// Evaluates a single tentative step directly from the current accepted state to the exact
    /// timestamp `target_s` (e.g., during safeguarded secant/bisection crossing localization).
    /// Accepted state and [`TranSink`] remain untouched until [`Self::accept_trial`] is called.
    pub fn step_to_exact(&mut self, target_s: f64) -> SimResult<TrialStep> {
        if self.pending_trial.is_some() {
            return Err(SimError::TransientFailure {
                time: self.t,
                reason: "previous trial step must be accepted or rejected before step_to_exact"
                    .to_string(),
            });
        }
        if !target_s.is_finite() || target_s <= self.t {
            return Err(SimError::TransientFailure {
                time: self.t,
                reason: format!(
                    "target_s ({target_s:.12e}) must be finite and greater than current time ({:.12e})",
                    self.t
                ),
            });
        }
        let h = target_s - self.t;
        let step_method = self.current_step_method();
        let h_prev = self.t_hist[0] - self.t_hist[1];
        let stop_is_bp = self
            .next_src_bp
            .is_some_and(|bp| (bp - target_s).abs() <= self.teps);
        let t_src = if stop_is_bp {
            target_s - self.teps
        } else {
            target_s
        };

        let iters = match self.solve_trial_point(step_method, h, h_prev, t_src) {
            Ok(iters) => {
                self.total_nr_iterations += iters;
                if let Err(SimError::NonFiniteSolution { unknown }) =
                    NonlinearSolver::ensure_finite(&self.x_trial)
                {
                    self.x_trial.copy_from_slice(&self.x_acc);
                    NonlinearSolver::sync_device_voltages(self.topo, &self.x_acc);
                    self.topo.soa.ext.restore_committed_state();
                    return Err(SimError::TransientFailure {
                        time: target_s,
                        reason: format!(
                            "non-finite value (overflow or NaN) in MNA unknown {unknown}"
                        ),
                    });
                }
                iters
            }
            Err(e) => {
                self.x_trial.copy_from_slice(&self.x_acc);
                NonlinearSolver::sync_device_voltages(self.topo, &self.x_acc);
                self.topo.soa.ext.restore_committed_state();
                return Err(e);
            }
        };

        self.topo
            .soa
            .ext
            .refresh_osdi_charges(&self.x_trial, target_s)?;
        let order = step_method.order();
        let r = if !self.has_reactive || matches!(self.stage, Stage::Startup | Stage::Damping) {
            0.0
        } else {
            self.solver.lte_ratio(
                self.topo,
                &self.x_trial,
                step_method,
                h,
                target_s,
                &self.t_hist,
                self.n_hist,
            )
        };

        self.pending_trial = Some(PendingTrial {
            t_new: target_s,
            h,
            lands: true,
            lands_on_barrier: target_s < self.tstop - self.teps,
            stop_is_bp,
            lte_ratio: r,
            order,
        });
        Ok(TrialStep {
            t_prev_s: self.t,
            t_next_s: target_s,
            h_s: h,
            lands_on_barrier: true,
            lte_ratio: r,
            nr_iterations: iters,
        })
    }

    /// Discards the pending tentative trial step and restores all OSDI states, hysteretic
    /// switches, and junction step limiters to the last accepted snapshot.
    pub fn reject_trial(&mut self) {
        if self.pending_trial.take().is_some() {
            self.rejected_steps += 1;
            self.x_trial.copy_from_slice(&self.x_acc);
            self.topo.soa.transient_time = self.t;
            NonlinearSolver::sync_device_voltages(self.topo, &self.x_acc);
            self.topo.soa.ext.restore_committed_state();
        }
    }

    /// Accepts the pending trial step, emits any output rows passed in `(t_prev, t_next]` to
    /// [`TranSink`], commits reactive histories, and snapshots committed OSDI state.
    #[inline]
    pub fn accept_trial(&mut self) -> SimResult<()> {
        let Some(trial) = self.pending_trial.take() else {
            return Err(SimError::TransientFailure {
                time: self.t,
                reason: "accept_trial called without a pending trial step".to_string(),
            });
        };

        let t_new = trial.t_new;
        while let Some(t_out) = self.grid.peek() {
            if t_out > t_new + self.teps || self.n_rows as u64 >= self.point_cap {
                break;
            }
            if (t_out - t_new).abs() <= self.teps
                || (self.jump_restart && self.stage == Stage::Startup)
            {
                if let Some(s) = self.sink.as_deref_mut() {
                    s.row(t_out, &self.x_trial)?;
                }
            } else {
                let third = if self.n_hist >= 2 {
                    (self.t_hist[1], self.x_acc_prev.as_slice())
                } else {
                    (f64::NAN, self.x_acc.as_slice())
                };
                interpolate_row_into(
                    t_out,
                    [(t_new, &self.x_trial), (self.t, &self.x_acc), third],
                    &mut self.row_buf,
                );
                if let Some(s) = self.sink.as_deref_mut() {
                    s.row(t_out, &self.row_buf)?;
                }
            }
            self.n_rows += 1;
            self.last_row_t = Some(t_out);
            self.grid.advance();
        }

        if self.solver.options.internal_points
            && t_new >= self.tstart
            && self.last_row_t.is_none_or(|tl| t_new > tl + self.teps)
            && self.grid.peek().is_some_and(|tr| t_new < tr - self.teps)
            && ((self.n_rows + self.grid.remaining()) as u64) < self.point_cap
        {
            if let Some(s) = self.sink.as_deref_mut() {
                s.row(t_new, &self.x_trial)?;
            }
            self.n_rows += 1;
            self.last_row_t = Some(t_new);
        }

        self.solver
            .cap_v_prev3
            .copy_from_slice(&self.topo.soa.cap_v_prev2);
        self.solver
            .ind_i_prev3
            .copy_from_slice(&self.topo.soa.ind_i_prev2);
        TransientSolver::commit_reactive_history(self.topo, t_new, &self.x_trial);
        self.x_acc_prev2.copy_from_slice(&self.x_acc_prev);
        self.x_acc_prev.copy_from_slice(&self.x_acc);
        self.x_acc.copy_from_slice(&self.x_trial);
        self.t_hist = [t_new, self.t_hist[0], self.t_hist[1]];
        self.n_hist = (self.n_hist + 1).min(4);
        self.accepted_steps += 1;
        self.t = t_new;

        let r = trial.lte_ratio;
        let order = trial.order;
        let h = trial.h;
        let fit = if r > (SAFETY / MAX_GROWTH).powi(order + 1) {
            (SAFETY * r.powf(-1.0 / f64::from(order + 1))).clamp(MIN_SHRINK, MAX_GROWTH)
        } else {
            MAX_GROWTH
        };
        let grow = if self.quantized {
            if fit >= 2.0 {
                2.0
            } else {
                1.0
            }
        } else if (1.0..MIN_GROWTH).contains(&fit) {
            1.0
        } else {
            fit
        };
        let next_from_step = match self.stage {
            Stage::Startup if self.fast_edge => h * BDF2_STARTUP_RATIO,
            Stage::Startup => h,
            Stage::Damping => h * BDF2_STARTUP_RATIO,
            Stage::Second if fit < 2.0 / BDF2_STARTUP_RATIO => {
                if self.quantized {
                    quantize_step(h * fit, self.hmax)
                } else {
                    h * fit
                }
            }
            Stage::Second => h * (2.0 / BDF2_STARTUP_RATIO),
            _ => h * grow,
        };
        // Landing on a non-breakpoint external barrier may artificially shorten `h`; do not
        // collapse the adaptive step estimate when LTE was clean.
        self.h_next = if trial.lands_on_barrier
            && !trial.stop_is_bp
            && self.stage == Stage::Running
            && r <= 0.5
        {
            next_from_step.max(self.h_next)
        } else {
            next_from_step
        };
        self.stage = match self.stage {
            Stage::Startup if self.fast_edge => Stage::Second,
            Stage::Startup => Stage::Damping,
            Stage::Damping => Stage::Second,
            Stage::Second | Stage::Running => Stage::Running,
        };

        self.jump_restart = false;
        if trial.lands && trial.stop_is_bp {
            self.jump_restart = TransientSolver::sources_jump_at(&self.topo.soa, self.t, self.teps);
            let gap = TransientSolver::next_source_breakpoint(
                &self.topo.soa,
                self.t,
                self.teps,
                self.tstop,
            );
            let (h1, fast) = restart_step(
                self.hmax,
                self.jump_restart,
                self.t - self.last_bp,
                gap.map_or(f64::INFINITY, |g| g - self.t),
            );
            self.fast_edge = fast;
            self.last_bp = self.t;
            let mut h1 = h1.min(self.h_next);
            if let Some(g) = gap {
                h1 = h1.min(0.25 * (g - self.t));
            }
            if self.quantized {
                h1 = quantize_step(h1, self.hmax);
            }
            self.h_next = h1.max(self.hmin);
            self.next_src_bp = gap;
            self.stage = Stage::Startup;
            self.n_hist = 1;
        }
        Ok(())
    }

    fn restore_sources_and_flags(&mut self) {
        if !self.finished {
            self.finished = true;
            self.topo.soa.is_transient = false;
            if let Some((v, i)) = self.saved_waveforms.take() {
                self.topo.soa.vsrc_waveforms = v;
                self.topo.soa.isrc_waveforms = i;
            }
        }
    }

    /// Finalizes the session, flushing any remaining output row coincident with the current time
    /// and restoring transient flags and source waveforms on the compiled topology.
    pub fn finish(mut self) -> SimResult<TranStats> {
        if self.pending_trial.is_some() {
            self.reject_trial();
        }
        while let Some(t_out) = self.grid.peek() {
            if t_out > self.t + self.teps || self.n_rows as u64 >= self.point_cap {
                break;
            }
            if let Some(s) = self.sink.as_deref_mut() {
                s.row(t_out, &self.x_acc)?;
            }
            self.n_rows += 1;
            self.last_row_t = Some(t_out);
            self.grid.advance();
        }
        let stats = self.stats();
        self.restore_sources_and_flags();
        Ok(stats)
    }
}

impl Drop for TransientSession<'_> {
    fn drop(&mut self) {
        self.restore_sources_and_flags();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn soa_with(w: SourceWaveform) -> DeviceSoaBuffer {
        DeviceSoaBuffer {
            vsrc_waveforms: vec![w],
            ..Default::default()
        }
    }

    fn pulse(v1: f64, v2: f64, td: f64, tr: f64) -> SourceWaveform {
        SourceWaveform::Pulse {
            dc_val: v1,
            v1,
            v2,
            td,
            tr,
            tf: tr,
            pw: 1e-9,
            per: 2e-9,
        }
    }

    #[test]
    fn a_steep_edge_from_zero_is_a_slope_corner_not_a_jump() {
        // 3.3 V in 10 ps: 3.3e11 V/s moves 3.3e-9 V across t +- 1e-20 s, far above an absolute floor near 0 V
        let teps = 1e-20;
        assert!(!TransientSolver::sources_jump_at(
            &soa_with(pulse(0.0, 3.3, 0.0, 10e-12)),
            0.0,
            teps
        ));
        assert!(!TransientSolver::sources_jump_at(
            &soa_with(pulse(0.0, 3.3, 0.0, 10e-12)),
            10e-12,
            teps
        ));
        // a delayed edge far from t = 0, where t +- teps rounds to t without the ulp floor
        assert!(!TransientSolver::sources_jump_at(
            &soa_with(pulse(0.0, 3.3, 1.0, 10e-12)),
            1.0,
            teps
        ));
    }

    #[test]
    fn a_vertical_step_is_a_jump() {
        let step = SourceWaveform::Pwl {
            dc_val: 0.0,
            points: vec![(0.0, 0.0), (1e-9, 0.0), (1e-9, 1.0), (2e-9, 1.0)],
            repeat: None,
            delay: 0.0,
        };
        assert!(TransientSolver::sources_jump_at(
            &soa_with(step),
            1e-9,
            1e-20
        ));
        assert!(TransientSolver::sources_jump_at(
            &soa_with(pulse(0.0, 1.0, 1.0, 0.0)),
            1.0,
            1e-20
        ));
    }

    #[test]
    fn restart_step_shrinks_only_at_fast_slope_corners() {
        let hmax = 10e-12;
        // a 10 ps ramp next to the corner: 1/32 of it, one backward-Euler step
        assert_eq!(
            restart_step(hmax, false, f64::INFINITY, 10e-12),
            (10e-12 / 32.0, true)
        );
        // a slow ramp: hmax / 8 and two damping steps
        assert_eq!(
            restart_step(hmax, false, 1e-9, 1e-9),
            (RESTART_FRACTION * hmax, false)
        );
        // a value jump keeps the damping restart whatever the segments
        assert_eq!(
            restart_step(hmax, true, 10e-12, 10e-12),
            (RESTART_FRACTION * hmax, false)
        );
    }

    /// `n x n` grid Laplacian with `4 + g` on the diagonal: the companion matrix family `G + g C` of an RC mesh.
    fn grid(n: usize, g: f64) -> rustspice_core::CscMatrix<f64> {
        let id = |i: usize, j: usize| i * n + j;
        let mut coords = Vec::new();
        for i in 0..n {
            for j in 0..n {
                if i + 1 < n {
                    coords.extend([(id(i, j), id(i + 1, j)), (id(i + 1, j), id(i, j))]);
                }
                if j + 1 < n {
                    coords.extend([(id(i, j), id(i, j + 1)), (id(i, j + 1), id(i, j))]);
                }
            }
        }
        let mut m = rustspice_core::CscMatrix::from_pattern(n * n, n * n, &coords);
        for c in 0..n * n {
            for k in m.col_ptr[c]..m.col_ptr[c + 1] {
                m.values[k] = if m.row_idx[k] == c { 4.0 + g } else { -1.0 };
            }
        }
        m
    }

    /// The cache holds every entry once (the live one in the solver, the others stored), in least-recently-used
    /// order, and a hit swaps in exactly the factors of its scale: on the unrolled tier and on the `faer` tier (whose
    /// factors are moved, not copied).
    #[test]
    fn factor_cache_swaps_factors_in_lru_order_without_duplicates() {
        for (n, faer) in [(6, false), (20, true)] {
            let dim = n * n;
            let b: Vec<f64> = (0..dim).map(|i| 1.0 + (i % 7) as f64).collect();
            let compile = || AdaptiveSparseSolver::compile(&grid(n, 1.0)).unwrap();
            let mut solver = compile();
            assert_eq!(
                matches!(
                    solver.kind,
                    crate::LinearSolverKind::CircuitKlu | crate::LinearSolverKind::FaerSupernodal
                ),
                faer,
                "{n}x{n} grid: tier {:?}",
                solver.kind
            );
            // the solution of every scale from a solver of its own
            let scales = [1.0, 2.0, 3.0, 4.0, 5.0];
            let reference = |g: f64| {
                let mut s = compile();
                let mut x = vec![0.0; dim];
                s.factorize_and_solve(&grid(n, g), &b, &mut x).unwrap();
                s.solve_cached(&b, &mut x).unwrap();
                x
            };
            let solve_live = |s: &mut AdaptiveSparseSolver| {
                let mut x = vec![0.0; dim];
                s.solve_cached(&b, &mut x).unwrap();
                x
            };
            let mut cache = FactorCache::default();
            let mut x = vec![0.0; dim];
            for &g in &scales {
                cache.stash_live(&mut solver);
                // the live factors moved into the cache
                assert!(cache.live.is_none() && !solver.has_valid_factorization());
                solver.factorize_and_solve(&grid(n, g), &b, &mut x).unwrap();
                cache.insert_live(g, solver.live_factor_bytes().unwrap());
            }
            // entries held, the live one included (factors with known byte size: up to 8; faer unknown-size: 4)
            let is_faer = solver.kind == crate::LinearSolverKind::FaerSupernodal;
            let held = if is_faer {
                FACTOR_CACHE_FAER_ENTRIES
            } else {
                scales.len()
            };
            assert_eq!(cache.live, Some(5.0));
            assert_eq!(
                cache.entries.len() + 1,
                held,
                "the live entry is not stored twice"
            );
            let keys = |c: &FactorCache| c.entries.iter().map(|(s, _)| *s).collect::<Vec<_>>();
            if is_faer {
                // four entries: the oldest scale was evicted
                assert_eq!(keys(&cache), [2.0, 3.0, 4.0]);
                assert!(!cache.restore(&mut solver, 1.0));
            } else {
                assert_eq!(keys(&cache), [1.0, 2.0, 3.0, 4.0]);
            }
            // a hit makes its factors live (bit-identical solution) and keeps the outgoing ones as the newest entry
            assert!(cache.restore(&mut solver, 3.0));
            assert_eq!(solve_live(&mut solver), reference(3.0));
            assert_eq!(cache.live, Some(3.0));
            assert_eq!(*keys(&cache).last().unwrap(), 5.0);
            assert!(cache.restore(&mut solver, 5.0));
            assert_eq!(solve_live(&mut solver), reference(5.0));
            assert!(cache.restore(&mut solver, 2.0));
            assert_eq!(solve_live(&mut solver), reference(2.0));
            assert_eq!(cache.entries.len() + 1, held);
            // a refactorization at a new scale keeps the live factors cached and evicts the least recently used
            cache.stash_live(&mut solver);
            solver
                .factorize_and_solve(&grid(n, 6.0), &b, &mut x)
                .unwrap();
            cache.insert_live(6.0, solver.live_factor_bytes().unwrap());
            assert_eq!(cache.live, Some(6.0));
            if is_faer {
                assert_eq!(keys(&cache), [3.0, 5.0, 2.0]);
            } else {
                assert_eq!(keys(&cache), [1.0, 4.0, 3.0, 5.0, 2.0]);
            }
            assert!(cache.restore(&mut solver, 2.0));
            assert_eq!(solve_live(&mut solver), reference(2.0));
            assert!(cache.restore(&mut solver, 6.0));
            assert_eq!(solve_live(&mut solver), reference(6.0));
        }
    }
}
