// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors
//! Reverse-mode derivatives of the converged, real-packed HB equations.
#![deny(unsafe_code)]
use super::*;
use crate::adjoint::parameters::{Kind, Param};
use rustspice_core::DeviceSoaBuffer as Soa;
use std::collections::BTreeSet;

#[derive(Default, Debug, Clone)]
pub struct AdjointOptions {
    pub params: Vec<String>,
    pub metrics: Vec<String>,
    pub peaks: Vec<String>,
    pub timing: bool,
}
#[derive(Clone, Debug, Serialize)]
pub struct Adjoint {
    pub schema: &'static str,
    pub tones_hz: Vec<f64>,
    pub harmonics: Vec<Harmonic>,
    pub solver_mode: &'static str,
    pub factorizations: usize,
    pub adjoint_solves: usize,
    pub wall_ms: Option<f64>,
    pub metrics: BTreeMap<String, Metric>,
}
#[derive(Clone, Debug, Serialize)]
pub struct Metric {
    pub value: f64,
    pub d_params: BTreeMap<String, f64>,
    pub d_em_y: Vec<Block>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peak_info: Option<PeakInfo>,
}
#[derive(Clone, Debug, Serialize)]
pub struct Block {
    pub name: String,
    pub block_ports: usize,
    pub harmonics: Vec<HarmonicGradient>,
}
#[derive(Clone, Debug, Serialize)]
pub struct HarmonicGradient {
    #[serde(flatten)]
    pub harmonic: Harmonic,
    pub d_phi_dy: Vec<[f64; 2]>,
}
#[derive(Clone, Debug, Serialize)]
pub struct PeakInfo {
    pub device: String,
    pub peak_sample_idx: usize,
    pub tied_peak: bool,
}

fn port_dz(sim: &Simulator, i: usize, order: usize) -> Z {
    if order == 0 {
        return Z::ONE;
    }
    let src = &sim.netlist.v_sources[i];
    let Some(port) = sim.netlist.rf.ports.get(&src.name) else {
        return Z::ONE;
    };
    if port.z.contains_key(&order) {
        return Z::ZERO;
    }
    if let Some(&gamma) = port.gamma.get(&order) {
        let dz = impedance(Z::ONE, gamma);
        return if dz.is_finite() { dz } else { Z::ZERO };
    }
    if port.file.is_some() {
        Z::ZERO
    } else {
        Z::ONE
    }
}

fn residual_derivative(
    sim: &Simulator,
    problem: &Problem<'_>,
    data: &Spectrum,
    p: &Param,
) -> SimResult<Vec<f64>> {
    let g = problem.g;
    let s = &sim.topology.soa;
    let mut df = vec![0.; g.dim()];
    let lines = if p.local() {
        let mut local = devices::local_derivative(sim, data, g, p)?;
        for row in &mut local.iq {
            for (v, scale) in row.iter_mut().zip(&problem.row_scale) {
                *v *= scale;
            }
        }
        g.project(&local.iq, &mut df);
        if local.lines.is_empty() {
            return Ok(df);
        }
        local.lines
    } else {
        p.add_dc_source(s, &mut df);
        vec![]
    };
    for h in &g.harmonics {
        let mut entries = p.matrix(&sim.netlist, s, h.omega().im);
        for (i, line) in lines.iter().enumerate() {
            line.stamp(&mut entries, s, i, h.omega().im);
        }
        for (r, c, mut z) in entries {
            if let Kind::Port(i) = p.kind {
                z *= port_dz(
                    sim,
                    i,
                    h.orders.iter().map(|k| k.unsigned_abs() as usize).sum(),
                );
            }
            g.add(
                &mut df,
                h,
                r,
                problem.row_scale[r] * z * g.read(&data.solution, h, c),
            );
        }
    }
    if let Kind::Port(i) = p.kind {
        let src = &sim.netlist.v_sources[i];
        if let SourceWaveform::Rf { tones, .. } = &src.waveform {
            for (j, tone) in tones.iter().enumerate() {
                if p.key != "z0" && j != usize::from(p.key.ends_with('2')) {
                    continue;
                }
                let h = g
                    .harmonics
                    .iter()
                    .find(|h| (tone.freq - h.freq_hz).abs() <= 1e-10 * tone.freq && h.index > 0)
                    .ok_or_else(|| bad("port tone absent from HB basis"))?;
                let phasor = Z::from_polar(tone.peak, tone.phase.to_radians() - TAU / 4.);
                let dlog = match p.key.as_str() {
                    "z0" => Z::from(0.5 / src.z0.re),
                    "dbm" | "dbm2" => Z::from(std::f64::consts::LN_10 / 20.),
                    _ => Z::I * 1f64.to_radians(),
                };
                g.add(&mut df, h, s.vsrc_branch_idx[i], -phasor * dlog);
            }
        }
    }
    Ok(df)
}

/// With real-packed coordinates lambda^T dF = Re(conj(lambda) dY V).
/// Hence the second coordinate is -Im(conj(lambda) V). The DC reader
/// symmetrizes Re(Y) before inserting it in the conductance matrix.
fn em_gradient(s: &Soa, problem: &Problem<'_>, x: &[f64], lambda: &[f64]) -> Vec<Block> {
    let g = problem.g;
    s.ext
        .touchstone_nports
        .iter()
        .map(|np| {
            let harmonics = g
                .harmonics
                .iter()
                .map(|h| {
                    let at = |v: &[f64], n: usize, scaled: bool| {
                        if n == 0 {
                            Z::ZERO
                        } else {
                            g.read(v, h, n - 1) * if scaled { problem.row_scale[n - 1] } else { 1. }
                        }
                    };
                    let terminal = |v: &[f64], (p, n), scaled| at(v, p, scaled) - at(v, n, scaled);
                    let product = |a, b| terminal(lambda, a, true).conj() * terminal(x, b, false);
                    let mut d_phi_dy = Vec::new();
                    for &a in &np.ports {
                        for &b in &np.ports {
                            let z = product(a, b);
                            d_phi_dy.push(if h.index == 0 {
                                [0.5 * (z.re + product(b, a).re), 0.]
                            } else {
                                [z.re, -z.im]
                            });
                        }
                    }
                    HarmonicGradient {
                        harmonic: h.clone(),
                        d_phi_dy,
                    }
                })
                .collect();
            Block {
                name: np.name.clone(),
                block_ports: np.ports.len(),
                harmonics,
            }
        })
        .collect()
}

struct Seed {
    value: f64,
    dx: Vec<f64>,
    dp: Vec<f64>,
    peak_info: Option<PeakInfo>,
}
impl Seed {
    fn new(g: &Grid, params: &[Param]) -> Self {
        Self {
            value: 0.,
            dx: vec![0.; g.dim()],
            dp: vec![0.; params.len()],
            peak_info: None,
        }
    }
    fn add(&mut self, source: &Seed, scale: f64) {
        for (v, d) in self
            .dx
            .iter_mut()
            .chain(&mut self.dp)
            .zip(source.dx.iter().chain(&source.dp))
        {
            *v += d * scale;
        }
    }
    fn voltage(&mut self, g: &Grid, h: &Harmonic, p: usize, n: usize, d: Z) {
        if p > 0 {
            g.add(&mut self.dx, h, p - 1, d);
        }
        if n > 0 {
            g.add(&mut self.dx, h, n - 1, -d);
        }
    }
}

fn seeds(
    sim: &Simulator,
    g: &Grid,
    data: &Spectrum,
    params: &[Param],
    options: &AdjointOptions,
) -> SimResult<BTreeMap<String, Seed>> {
    let s = &sim.topology.soa;
    let x = &data.solution;
    let new = || Seed::new(g, params);
    let mut dc = new();
    let mut out = new();
    let mut input = new();
    let mut pav = new();
    let mut im = new();
    let mut phase = new();
    let first_input = data.ports.iter().find(|p| p.driven).map(|p| p.portnum);
    let first_load = data.ports.iter().find(|p| !p.driven).map(|p| p.portnum);
    let fundamental = |h: &Harmonic| h.orders.iter().map(|v| v.abs()).sum::<i32>() == 1;
    let first = g.harmonics.iter().find(|h| fundamental(h)).unwrap().index;
    for (i, src) in sim.netlist.v_sources.iter().enumerate() {
        let br = s.vsrc_branch_idx[i];
        dc.dx[br] -= src.waveform.dc_value();
        for (k, p) in params.iter().enumerate() {
            if p.kind == Kind::V(i) {
                dc.dp[k] -= x[br];
            }
        }
        let Some(number) = src.portnum else { continue };
        let port = data.ports.iter().find(|p| p.portnum == number).unwrap();
        let (r, n) = (src.n_pos, src.n_neg);
        let z = Z::new(port.z0_ohm[0], port.z0_ohm[1]);
        pav.value += port.pav_w;
        for h in &g.harmonics {
            let k = h.index;
            let v = port.voltage[k];
            let j = -g.read(x, h, br);
            let a = v + z * j;
            if k == first && data.summary.am_pm_deg.is_some() {
                // d arg(z) = Im(dz/z)
                if Some(number) == first_load {
                    phase.voltage(g, h, r, n, Z::I * 1f64.to_degrees() / v.conj());
                } else if Some(number) == first_input {
                    let d = -Z::I * 1f64.to_degrees() / a.conj();
                    phase.voltage(g, h, r, n, d);
                    g.add(&mut phase.dx, h, br, -z.conj() * d);
                    for (l, p) in params.iter().enumerate() {
                        if p.kind == Kind::Port(i) && p.key == "z0" {
                            phase.dp[l] += (d.conj() * j * reference_dz(sim, i)).re;
                        }
                    }
                }
            }
            let product = matches!(h.orders.as_slice(), [2, -1] | [-1, 2] | [-2, 1] | [1, -2]);
            let (w, sign) = if fundamental(h) {
                if port.driven {
                    if let SourceWaveform::Rf { tones, .. } = &src.waveform {
                        for (l, p) in params.iter().enumerate() {
                            if p.kind != Kind::Port(i) {
                                continue;
                            }
                            for (idx, t) in tones
                                .iter()
                                .enumerate()
                                .filter(|(_, t)| (t.freq - h.freq_hz).abs() < 1e-10 * t.freq)
                            {
                                let power = t.peak.powi(2) / (8. * z.re);
                                if p.key.starts_with("dbm")
                                    && idx == usize::from(p.key.ends_with('2'))
                                {
                                    pav.dp[l] += power * std::f64::consts::LN_10 / 10.;
                                } else if p.key == "z0" {
                                    pav.dp[l] +=
                                        power * (1. / src.z0.re - reference_dz(sim, i).re / z.re);
                                }
                            }
                        }
                    } else {
                        let d = a / (4. * z.re);
                        pav.voltage(g, h, r, n, d);
                        g.add(&mut pav.dx, h, br, -z.conj() * d);
                        for (l, p) in params.iter().enumerate() {
                            if p.kind == Kind::Port(i) && p.key == "z0" {
                                let dz = reference_dz(sim, i);
                                pav.dp[l] += (d.conj() * dz * j).re
                                    - a.norm_sqr() * dz.re / (8. * z.re * z.re);
                            }
                        }
                    }
                    (&mut input, 1.)
                } else {
                    (&mut out, -1.)
                }
            } else if product && !port.driven {
                (&mut im, -1.)
            } else {
                continue;
            };
            w.value += sign * port.powers[k];
            w.voltage(g, h, r, n, 0.5 * sign * j);
            g.add(&mut w.dx, h, br, -0.5 * sign * v);
        }
    }
    for (i, src) in sim.netlist.i_sources.iter().enumerate() {
        let (r, n) = (src.n_pos, src.n_neg);
        dc.voltage(g, &g.harmonics[0], r, n, Z::from(-src.waveform.dc_value()));
        for (k, p) in params.iter().enumerate() {
            if p.kind == Kind::I(i) {
                dc.dp[k] -= Soa::node_voltage(x, r) - Soa::node_voltage(x, n);
            }
        }
    }
    let summary = &data.summary;
    dc.value = summary.pdc_w.unwrap_or_default();
    let mut seeds = BTreeMap::new();
    let db = 10. / std::f64::consts::LN_10;
    let mut combine = |name: &str, value: Option<f64>, terms: &[(&Seed, f64)]| {
        if let Some(value) = value {
            let mut metric = new();
            metric.value = value;
            for &(source, scale) in terms {
                metric.add(source, scale);
            }
            seeds.insert(name.to_string(), metric);
        }
    };
    let po = (&out, db / out.value);
    let pi = (&input, db / input.value);
    let pa = (&pav, db / pav.value);
    combine("pdc_w", summary.pdc_w, &[(&dc, 1.)]);
    combine("pout_dbm", summary.pout_dbm, &[po]);
    combine("pin_delivered_dbm", summary.pin_delivered_dbm, &[pi]);
    for name in ["gain_db", "gt_db"] {
        combine(name, summary.gt_db, &[po, (&pav, -pa.1)]);
    }
    combine("gp_db", summary.gp_db, &[po, (&input, -pi.1)]);
    combine(
        "de_pct",
        summary.de_pct,
        &[
            (&out, 100. / dc.value),
            (&dc, -100. * out.value / dc.value.powi(2)),
        ],
    );
    combine(
        "pae_pct",
        summary.pae_pct,
        &[
            (&out, 100. / dc.value),
            (&input, -100. / dc.value),
            (&dc, -100. * (out.value - input.value) / dc.value.powi(2)),
        ],
    );
    combine("am_pm_deg", summary.am_pm_deg, &[(&phase, 1.)]);
    combine(
        "imd3_dbc",
        summary.imd3_dbc,
        &[(&im, db / im.value), (&out, -po.1)],
    );
    combine(
        "oip3_dbm",
        summary.oip3_dbm,
        &[(&out, 1.5 * po.1), (&im, -0.5 * db / im.value)],
    );
    combine(
        "iip3_dbm",
        summary.iip3_dbm,
        &[pa, (&out, 0.5 * po.1), (&im, -0.5 * db / im.value)],
    );
    peaks::append(&mut seeds, sim, g, data, params, options)?;
    if !options.metrics.is_empty() {
        let mut keep = BTreeSet::new();
        for name in &options.metrics {
            let key = name.trim().to_ascii_lowercase();
            if !seeds.contains_key(&key) {
                return Err(bad(format!(
                    "unknown or inapplicable HB adjoint metric `{name}`"
                )));
            }
            keep.insert(key);
        }
        seeds.retain(|key, _| keep.contains(key) || key.contains(':'));
    }
    Ok(seeds)
}

fn reference_dz(sim: &Simulator, i: usize) -> Z {
    let rf = &sim.netlist.rf;
    if rf.pull.as_ref().is_some_and(|p| {
        p.source && p.harmonic == 1 && Some(p.port) == sim.netlist.v_sources[i].portnum
    }) {
        port_dz(sim, i, 1)
    } else {
        Z::ONE
    }
}

mod peaks;

pub(super) fn compute(
    sim: &Simulator,
    problem: &mut Problem<'_>,
    data: &Spectrum,
    params: &[Param],
    options: &AdjointOptions,
) -> SimResult<Adjoint> {
    let start = std::time::Instant::now();
    let g = problem.g;
    let seeds = seeds(sim, g, data, params, options)?;
    let state = problem.evaluate(&data.solution, 1.)?;
    let jac = Jacobian {
        grid: g,
        linear: &problem.linear,
        samples: state.derivatives,
    };
    let solver = jac.factor_transpose(problem.iterative)?;
    let mut metrics = BTreeMap::new();
    let mut adjoints = Vec::new();
    for (name, mut seed) in seeds {
        for v in &mut seed.dx {
            *v = -*v;
        }
        let lambda = solver.solve(&jac, &seed.dx)?;
        let d_em_y = em_gradient(&sim.topology.soa, problem, &data.solution, &lambda);
        let d_params = params
            .iter()
            .zip(seed.dp)
            .map(|(p, d)| (p.name.clone(), d))
            .collect();
        metrics.insert(
            name.clone(),
            Metric {
                value: seed.value,
                d_params,
                d_em_y,
                peak_info: seed.peak_info,
            },
        );
        adjoints.push((name, lambda));
    }
    // Stream columns of F_p through all adjoints without storing a dense
    // Jacobian w.r.t. parameters. No linear solve occurs in this loop.
    for p in params {
        let df = residual_derivative(sim, problem, data, p)?;
        for (name, lambda) in &adjoints {
            let d = metrics
                .get_mut(name)
                .unwrap()
                .d_params
                .get_mut(&p.name)
                .unwrap();
            *d += df.iter().zip(lambda).map(|(f, l)| f * l).sum::<f64>();
            if !d.is_finite() {
                return Err(bad(format!(
                    "nonfinite derivative of {name} w.r.t. {}",
                    p.name
                )));
            }
        }
    }
    Ok(Adjoint {
        schema: "rustspice.hb-adjoint.v1",
        tones_hz: data.tones_hz.clone(),
        harmonics: data.harmonics.clone(),
        solver_mode: data.solver_mode,
        factorizations: usize::from(!problem.iterative),
        adjoint_solves: metrics.len(),
        wall_ms: options
            .timing
            .then(|| start.elapsed().as_secs_f64() * 1000.),
        metrics,
    })
}
