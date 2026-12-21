// SPDX-License-Identifier: Apache-2.0
//! Shooting Newton using a rollback-safe transient flow map.
#![deny(unsafe_code)]
use super::*;
use crate::{TranSpec, TransientSession};
use faer::prelude::*;
use rustspice_core::{rf::Pss, CompiledTopology};

const POINTS: usize = 512;
fn advance(tran: &mut TransientSession<'_>, t: f64) -> SimResult<()> {
    while tran.time_s() < t {
        tran.propose_step(t)?;
        tran.accept_trial()?;
    }
    Ok(())
}
struct Period {
    samples: Vec<Vec<f64>>,
    residual: Vec<f64>,
    norm: f64,
}
fn shoot(
    tran: &mut TransientSession<'_>,
    base: &CompiledTopology,
    pss: &Pss,
    x: &[f64],
) -> SimResult<Period> {
    tran.restart_period(base, pss.tstab, x)?;
    let mut samples = vec![x.to_vec()];
    for k in 1..=POINTS {
        let t = pss.tstab + (k as f64 / POINTS as f64) / pss.fund;
        advance(tran, t)?;
        samples.push(tran.accepted_solution().to_vec());
    }
    let residual: Vec<_> = tran
        .accepted_solution()
        .iter()
        .zip(x)
        .map(|(end, start)| end - start)
        .collect();
    let norm = peak(&residual);
    Ok(Period {
        samples,
        residual,
        norm,
    })
}
impl Simulator {
    pub fn run_pss(&mut self, spec: &Pss) -> SimResult<Spectrum> {
        let periodic = |f: f64| {
            let ratio = f / spec.fund;
            ratio.is_finite() && ratio.round() >= 1. && (ratio - ratio.round()).abs() <= 1e-10
        };
        let soa = &self.topology.soa;
        for drive in soa.vsrc_waveforms.iter().chain(&soa.isrc_waveforms) {
            match drive {
                SourceWaveform::Rf { tones, .. } if tones.iter().any(|t| !periodic(t.freq)) => {
                    return Err(bad("PSS requires commensurate RF tones"))
                }
                SourceWaveform::Sin { freq, theta, .. } if *theta != 0. || !periodic(*freq) => {
                    return Err(bad("PSS requires a periodic sine source"))
                }
                SourceWaveform::Pulse { per, .. } if !periodic(1. / per) => {
                    return Err(bad("PSS pulse period does not divide the requested period"))
                }
                _ => {}
            }
        }
        let period = 1. / spec.fund;
        let mut ts = TranSpec::new(period / POINTS as f64, spec.tstab + period);
        ts.tmax = Some(ts.tstep);
        let n = self.topology.soa.mna_dim;
        let limits = self.nonlinear_solver.limits;
        limits.check_points("pss_sensitivity", n as f64, n)?;
        let mut session = TransientSession::new(
            &mut self.transient_solver,
            &mut self.topology,
            self.backend.as_ref(),
            &mut self.linear_solver,
            &mut self.nonlinear_solver,
            &ts,
            &self.netlist.initial_conditions,
            None,
        )?;
        advance(&mut session, spec.tstab)?;
        let base = session.checkpoint();
        let mut x = session.accepted_solution().to_vec();
        let mut result = shoot(&mut session, &base, spec, &x)?;
        for iter in 0..=spec.maxiter {
            if result.norm <= spec.reltol * peak(&x).max(1.) {
                drop(session);
                let mut spectrum = self.period_spectrum(
                    spec.fund,
                    spec.tstab,
                    result.samples,
                    "rustspice.pss.v1",
                    "shooting",
                )?;
                spectrum.iterations = iter;
                spectrum.residual_norm = result.norm;
                return Ok(spectrum);
            }
            if iter == spec.maxiter {
                break;
            }
            let mut j = faer::Mat::<f64>::zeros(n, n);
            for c in 0..n {
                let h = 2e-6 * x[c].abs().max(0.01);
                let mut trial = x.clone();
                trial[c] += h;
                let plus = shoot(&mut session, &base, spec, &trial)?;
                for r in 0..n {
                    j[(r, c)] = (plus.residual[r] - result.residual[r]) / h;
                }
            }
            let delta = j
                .partial_piv_lu()
                .solve(faer::Col::from_fn(n, |i| result.residual[i]));
            let mut found = false;
            for k in 0..10 {
                let scale = 0.5f64.powi(k);
                let trial: Vec<_> = x
                    .iter()
                    .zip(delta.as_slice())
                    .map(|(x, d)| x - scale * d)
                    .collect();
                if !peak(&trial).is_finite() {
                    continue;
                }
                if let Ok(next) = shoot(&mut session, &base, spec, &trial) {
                    if next.norm < result.norm {
                        x = trial;
                        result = next;
                        found = true;
                        break;
                    }
                }
            }
            if !found {
                return Err(SimError::ConvergenceFailure {
                    iterations: iter + 1,
                    residual: result.norm,
                });
            }
        }
        Err(SimError::ConvergenceFailure {
            iterations: spec.maxiter,
            residual: result.norm,
        })
    }

    /// Convert one uniformly sampled period, including its endpoint, to
    /// the same phasor and power convention as harmonic balance.
    pub fn period_spectrum(
        &self,
        fund: f64,
        start: f64,
        rows: Vec<Vec<f64>>,
        schema: &'static str,
        mode: &'static str,
    ) -> SimResult<Spectrum> {
        let n = self.topology.soa.mna_dim;
        let count = rows.len().saturating_sub(1);
        if count < 32 || !count.is_power_of_two() || rows.iter().any(|r| r.len() != n) {
            return Err(bad("expected 2^k + 1 period samples"));
        }
        let k = (count / 2 - 1).min(63);
        let spec = Hb {
            tones: vec![fund],
            nharm: vec![k],
            maxorder: k,
            oversample: 1,
        };
        let g = Grid::new(&spec, n, &self.nonlinear_solver.limits)?;
        let mut x = vec![0.; g.dim()];
        for col in 0..n {
            let mut z: Vec<_> = rows[..count].iter().map(|r| Z::new(r[col], 0.)).collect();
            grid::radix2(&mut z, false);
            for h in &g.harmonics {
                let scale = if h.index == 0 { 1. } else { 2. } / count as f64;
                g.add(
                    &mut x,
                    h,
                    col,
                    z[h.index] * Z::from_polar(scale, -TAU * start * h.freq_hz),
                );
            }
        }
        let mut result = Spectrum::new(self, &g, vec![fund], x, schema, mode);
        result.summary.max_dt_k = rustspice_core::watchdog::max_dt(&self.topology.soa, &rows);
        result.samples = rows;
        result.times = (0..=count)
            .map(|k| start + k as f64 / (count as f64 * fund))
            .collect();
        Ok(result)
    }
}
