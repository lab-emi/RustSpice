// SPDX-License-Identifier: Apache-2.0
//! Almost-periodic harmonic balance on a tensor-product phase grid.
//! All circuit matrices are real except for the per-frequency AC stamps.
//! Time samples use independent device history and fixed reduction order.
#![deny(unsafe_code)]
pub mod adjoint;
mod devices;
mod grid;
mod jacobian;
mod shooting;
mod spectrum;
use crate::{ac::ComplexAcSystem, Simulator};
use devices::{Entry, Evaluator};
use grid::Grid;
pub use grid::Harmonic;
use jacobian::{linear_product, Jacobian};
use num_complex::Complex64 as Z;
use rustspice_core::{
    rf::Hb, ResourceLimits, SimError, SimResult, SourceWaveform, TouchstoneNetwork,
};
use serde::Serialize;
pub use spectrum::{PortResult, Spectrum, Summary};
use std::{collections::BTreeMap, f64::consts::TAU};

pub(crate) fn bad(message: impl Into<String>) -> SimError {
    SimError::TopologyError(message.into())
}
fn peak(v: &[f64]) -> f64 {
    v.iter().fold(0f64, |m, v| {
        if v.is_finite() {
            m.max(v.abs())
        } else {
            f64::INFINITY
        }
    })
}

fn source(w: &SourceWaveform, grid: &Grid, f0: f64) -> SimResult<Vec<Z>> {
    let mut out = vec![Z::ZERO; grid.harmonics.len()];
    let mut drive = |freq: f64, peak: f64, phase: f64| -> SimResult<()> {
        let h = grid
            .harmonics
            .iter()
            .find(|h| (freq - h.freq_hz).abs() <= 1e-10 * freq && h.index > 0)
            .ok_or_else(|| bad(format!("source frequency {freq} is absent from HB basis")))?;
        out[h.index] += Z::from_polar(peak, phase.to_radians() - TAU / 4.);
        Ok(())
    };
    match w {
        SourceWaveform::Dc(_) => {}
        SourceWaveform::Rf { tones, .. } => {
            for tone in tones {
                drive(tone.freq, tone.peak, tone.phase)?
            }
        }
        SourceWaveform::Sin {
            vo,
            va,
            freq,
            phase,
            td,
            theta,
            ..
        } if *theta == 0. => {
            drive(*freq, *va, *phase - 360. * freq * td)?;
            out[0] = (*vo - w.dc_value()).into();
        }
        SourceWaveform::Pulse { per, .. } if (*per * f0 - 1.).abs() < 1e-8 => {
            let mut z = (0..grid.n1)
                .map(|i| Z::new(w.evaluate_at((1. + i as f64 / grid.n1 as f64) / f0), 0.))
                .collect::<Vec<_>>();
            grid::radix2(&mut z, false);
            for h in &grid.harmonics {
                if h.orders.get(1).copied().unwrap_or_default() == 0 {
                    out[h.index] = z[h.orders[0] as usize]
                        * (if h.index == 0 { 1. } else { 2. } / grid.n1 as f64);
                }
            }
            out[0].re -= w.dc_value();
        }
        _ => {
            return Err(bad(
                "HB requires DC, undamped sinusoidal, RF or fundamental-period PULSE sources",
            ))
        }
    }
    Ok(out)
}

fn excitation(sim: &Simulator, g: &Grid, f0: f64) -> SimResult<Vec<f64>> {
    let s = &sim.topology.soa;
    let mut rhs = vec![0.; g.dim()];
    for (i, w) in s.vsrc_waveforms.iter().enumerate() {
        for (h, v) in g.harmonics.iter().zip(source(w, g, f0)?) {
            g.add(&mut rhs, h, s.vsrc_branch_idx[i], v)
        }
    }
    for (i, w) in s.isrc_waveforms.iter().enumerate() {
        for (h, v) in g.harmonics.iter().zip(source(w, g, f0)?) {
            for (p, sign) in [(s.isrc_n_pos[i], -1.), (s.isrc_n_neg[i], 1.)] {
                if p > 0 {
                    g.add(&mut rhs, h, p - 1, v * sign)
                }
            }
        }
    }
    Ok(rhs)
}

pub fn impedance(z0: Z, gamma: [f64; 2]) -> Z {
    let g = Z::new(gamma[0], gamma[1]);
    if g == Z::ONE {
        return Z::new(f64::INFINITY, 0.);
    }
    (z0.conj() + g * z0) / (Z::ONE - g)
}

fn network(sim: &mut Simulator, g: &Grid, op: &[f64]) -> SimResult<Vec<Vec<Entry>>> {
    let mut system = ComplexAcSystem::assemble_network(&mut sim.topology, op, &[], false)?;
    let mut dc = Vec::new();
    let jac = &sim.topology.jacobian;
    for c in 0..g.n {
        for j in jac.col_ptr[c]..jac.col_ptr[c + 1] {
            if jac.values[j] != 0. {
                dc.push((jac.row_idx[j], c, jac.values[j].into()))
            }
        }
    }
    let mut loads = Vec::new();
    let mut used = std::collections::BTreeSet::new();
    for (i, src) in sim.netlist.v_sources.iter().enumerate() {
        let Some(number) = src.portnum else { continue };
        if !used.insert(number) {
            return Err(bad("duplicate RF port number"));
        }
        let port = sim
            .netlist
            .rf
            .ports
            .get(&src.name)
            .cloned()
            .unwrap_or_default();
        let file = port
            .file
            .as_ref()
            .map(|p| TouchstoneNetwork::load_file(p.as_ref()))
            .transpose()?;
        if file.as_ref().is_some_and(|f| f.num_ports != 1) {
            return Err(bad("z_file requires one port"));
        }
        loads.push((sim.topology.soa.vsrc_branch_idx[i], src.z0, port, file));
    }
    let mut linear = vec![dc];
    for h in g.harmonics.iter().skip(1) {
        let mut terms = Vec::new();
        let mut opens = Vec::new();
        let order = h
            .orders
            .iter()
            .map(|x| x.unsigned_abs() as usize)
            .sum::<usize>();
        for (br, z0, port, file) in &loads {
            let z = if let Some(&[r, x]) = port.z.get(&order) {
                Z::new(r, x)
            } else if let Some(&gamma) = port.gamma.get(&order) {
                impedance(*z0, gamma)
            } else if let Some(file) = file {
                let (r, x) = file.eval_y(h.freq_hz)[0];
                if r == 0. && x == 0. {
                    Z::new(f64::INFINITY, 0.)
                } else {
                    Z::ONE / Z::new(r, x)
                }
            } else {
                *z0
            };
            if z.is_finite() {
                terms.push((*br, z))
            } else {
                opens.push(*br)
            }
        }
        let mut a = system.harmonic(h.omega().im, &terms);
        for br in opens {
            a.retain(|&(r, _, _)| r != br);
            a.push((br, br, Z::ONE));
        }
        linear.push(a);
    }
    Ok(linear)
}

struct Problem<'a> {
    g: &'a Grid,
    linear: Vec<Vec<Entry>>,
    drive: Vec<f64>,
    eval: Evaluator,
    backend: &'a dyn rustspice_core::ComputeBackend,
    f0: f64,
    iterative: bool,
    iterations: usize,
    row_scale: Vec<f64>,
    dc_constraints: Vec<(usize, f64)>,
}
struct State {
    residual: Vec<f64>,
    derivatives: Vec<Vec<Entry>>,
    norm: f64,
}
impl Problem<'_> {
    /// OSDI may expose normalized differential unknowns whose rate
    /// equations have units of seconds^-1. Equilibrate these rows once,
    /// using the tangent at the bias point. For a disabled integrator
    /// d(x)/dt=0, retain its DC initial value to fix the free constant.
    fn initialize_states(&mut self, op: &[f64]) -> SimResult<()> {
        let (_, entries) = self.eval.sample(self.backend, op, 0.)?;
        let mut differential = vec![false; op.len()];
        for &(r, c, z) in &entries {
            if r == c && z.im.abs() >= 0.1 {
                differential[r] = true;
            }
        }
        if !differential.iter().any(|&v| v) {
            return Ok(());
        }
        let mut dc = BTreeMap::new();
        for &(r, c, z) in self.linear[0].iter().chain(&entries) {
            if differential[r] {
                *dc.entry((r, c)).or_insert(0.) += z.re;
            }
        }
        for (r, _) in differential.iter().enumerate().filter(|(_, v)| **v) {
            let conductance = dc
                .range((r, 0)..=(r, usize::MAX))
                .map(|(_, x)| x.abs())
                .fold(0., f64::max);
            let scale = 1. / conductance.max(TAU * self.f0);
            self.row_scale[r] = scale;
            if conductance == 0. {
                self.dc_constraints.push((r, op[r]));
                self.linear[0].push((r, r, (1. / scale).into()));
            }
        }
        for (r, _, z) in self.linear.iter_mut().flatten() {
            *z *= self.row_scale[*r];
        }
        Ok(())
    }

    fn evaluate(&mut self, x: &[f64], alpha: f64) -> SimResult<State> {
        let mut residual = linear_product(self.g, &self.linear, x);
        let mut derivatives = Vec::with_capacity(self.g.count);
        let mut iq = Vec::with_capacity(self.g.count);
        for (t, row) in self.g.samples(x).iter().enumerate() {
            let time = (t % self.g.n1) as f64 / (self.g.n1 as f64 * self.f0);
            let (mut currents, mut entries) = self.eval.sample(self.backend, row, time)?;
            for (v, s) in currents.iter_mut().zip(&self.row_scale) {
                *v *= s;
            }
            for (r, _, d) in &mut entries {
                *d *= self.row_scale[*r];
            }
            derivatives.push(entries);
            iq.push(currents);
        }
        self.g.project(&iq, &mut residual);
        for &(r, bias) in &self.dc_constraints {
            residual[r] -= bias;
        }
        for (r, s) in residual.iter_mut().zip(&self.drive) {
            *r -= alpha * s;
        }
        let norm = peak(&residual);
        Ok(State {
            residual,
            derivatives,
            norm,
        })
    }
    fn newton(&mut self, mut x: Vec<f64>, alpha: f64) -> SimResult<(Vec<f64>, f64)> {
        let mut state = self.evaluate(&x, alpha)?;
        for _ in 0..35 {
            if state.norm < 1e-10 {
                return Ok((x, state.norm));
            }
            if !state.norm.is_finite() {
                break;
            }
            self.iterations += 1;
            let jac = Jacobian {
                grid: self.g,
                linear: &self.linear,
                samples: state.derivatives,
            };
            let delta = if self.iterative {
                jac.gmres(&state.residual)?
            } else {
                jac.direct(&state.residual)?
            };
            if !peak(&delta).is_finite() {
                break;
            }
            let mut step = 1.;
            let mut next = None;
            for _ in 0..16 {
                let trial = x
                    .iter()
                    .zip(&delta)
                    .map(|(x, d)| x - step * d)
                    .collect::<Vec<_>>();
                let s = self.evaluate(&trial, alpha)?;
                if s.norm < state.norm * (1. - 1e-4 * step) {
                    next = Some((trial, s));
                    break;
                }
                step *= 0.5;
            }
            let Some((trial, s)) = next else { break };
            state = s;
            x = trial;
        }
        Err(SimError::ConvergenceFailure {
            iterations: self.iterations,
            residual: state.norm,
        })
    }
}

impl Simulator {
    /// Solve a periodic or two-frequency HB problem. The converged packed
    /// solution is reusable for a nearby load or drive on the same basis.
    pub fn run_hb(
        &mut self,
        spec: &Hb,
        initial_guess: Option<&[f64]>,
        gmres_threshold: usize,
    ) -> SimResult<Spectrum> {
        self.solve_hb(spec, initial_guess, gmres_threshold, None)
    }

    pub fn run_hb_adjoint(
        &mut self,
        spec: &Hb,
        initial_guess: Option<&[f64]>,
        gmres_threshold: usize,
        options: &adjoint::AdjointOptions,
    ) -> SimResult<Spectrum> {
        self.solve_hb(spec, initial_guess, gmres_threshold, Some(options))
    }

    fn solve_hb(
        &mut self,
        spec: &Hb,
        initial_guess: Option<&[f64]>,
        gmres_threshold: usize,
        options: Option<&adjoint::AdjointOptions>,
    ) -> SimResult<Spectrum> {
        let params = if let Some(options) = options {
            self.rf_parameters(&options.params)?
        } else {
            vec![]
        };
        let g = Grid::new(
            spec,
            self.topology.soa.mna_dim,
            &self.nonlinear_solver.limits,
        )?;
        let op = self.run_dc_op()?.solution;
        let linear = network(self, &g, &op)?;
        let drive = excitation(self, &g, spec.tones[0])?;
        let iterative = g.dim() > gmres_threshold;
        let mut problem = Problem {
            g: &g,
            linear,
            drive,
            eval: Evaluator::new(self.topology.clone()),
            backend: self.backend.as_ref(),
            f0: spec.tones[0],
            iterative,
            iterations: 0,
            row_scale: vec![1.; g.n],
            dc_constraints: vec![],
        };
        problem.initialize_states(&op)?;
        let mut dc = vec![0.; g.dim()];
        dc[..g.n].copy_from_slice(&op);
        let start = initial_guess
            .filter(|x| x.len() == dc.len())
            .map_or_else(|| dc.clone(), |x| x.to_vec());
        let (x, norm) = match problem.newton(start, 1.) {
            Ok(done) => done,
            Err(SimError::ConvergenceFailure { .. }) => {
                let mut x = dc;
                let mut level = 0.;
                let mut step = 0.125_f64;
                loop {
                    let alpha = (level + step).min(1.);
                    match problem.newton(x.clone(), alpha) {
                        Ok((next, residual)) => {
                            if alpha == 1. {
                                break (next, residual);
                            }
                            x = next;
                            level = alpha;
                            step *= 1.6;
                        }
                        Err(SimError::ConvergenceFailure { .. }) if step > 1e-5 => step *= 0.5,
                        Err(e) => return Err(e),
                    }
                }
            }
            Err(e) => return Err(e),
        };
        let mode = if iterative { "gmres" } else { "direct" };
        let mut data = Spectrum::new(self, &g, spec.tones.clone(), x, "rustspice.hb.v1", mode);
        data.iterations = problem.iterations;
        data.residual_norm = norm;
        if let Some(options) = options {
            data.adjoint = Some(adjoint::compute(
                self,
                &mut problem,
                &data,
                &params,
                options,
            )?);
        }
        Ok(data)
    }
}
