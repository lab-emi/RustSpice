// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors
//! Real scalar .sp objectives. A holomorphic sensitivity z contributes
//! [Re(c z), -Im(c z)] when the objective differential is Re(c dS).
#![deny(unsafe_code)]
use super::*;
use crate::adjoint::parameters::{Entry, Kind, LineTangent};
use num_complex::Complex64 as Z;
use rustspice_core::{DeviceSoaBuffer as Soa, Netlist};
use std::collections::BTreeSet;

type Pair = (f64, f64);
type Port = (usize, usize, usize, usize, c64);
const DB: f64 = 10. / std::f64::consts::LN_10;

#[derive(Clone, Debug, Serialize, Default)]
pub struct SpMetricAdjoints {
    pub frequencies: Vec<SpFrequencyAdjoints>,
}
#[derive(Clone, Debug, Serialize, Default)]
pub struct SpFrequencyAdjoints {
    pub freq_hz: f64,
    pub metrics: BTreeMap<String, SpMetric>,
    /// Complex dS/dp, row-major, also used to transform differential pairs.
    pub ds_dp: BTreeMap<String, Vec<Pair>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sdd_adjoints: Vec<NPortSAdjoint>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub dsdd_dp: BTreeMap<String, Vec<Pair>>,
}
#[derive(Clone, Debug, Serialize)]
pub struct SpMetric {
    pub value: f64,
    pub d_phi_dp: BTreeMap<String, f64>,
    pub d_phi_dy: Vec<SpBlockGradient>,
}
#[derive(Clone, Debug, Serialize)]
pub struct SpBlockGradient {
    pub name: String,
    pub block_ports: usize,
    pub d_phi_dy: Vec<[f64; 2]>,
}

fn z(a: Pair) -> Z {
    Z::new(a.0, a.1)
}
fn complex(a: c64) -> Z {
    Z::new(a.re, a.im)
}
fn pair(a: Z) -> Pair {
    (a.re, a.im)
}
fn diff(v: &[c64], (p, n): (usize, usize)) -> Z {
    let at = |i| if i == 0 { Z::ZERO } else { complex(v[i - 1]) };
    at(p) - at(n)
}
fn voltage(v: &[Pair], (p, n): (usize, usize)) -> Z {
    let at = |i| if i == 0 { Z::ZERO } else { z(v[i - 1]) };
    at(p) - at(n)
}

/// Add C conj(lambda_2) for the normalized current covariance C.
pub(super) fn inject(rhs: &mut [c64], (p, n): (usize, usize), transfer: c64, weight: f64) {
    let u = c64::new(transfer.re * weight, -transfer.im * weight);
    if p > 0 {
        rhs[p - 1] += u;
    }
    if n > 0 {
        rhs[n - 1] -= u;
    }
}

struct NoiseState {
    soa: Soa,
    x: Vec<f64>,
}
impl NoiseState {
    fn sources(&mut self, f: f64, temp: f64) -> SimResult<BTreeMap<(usize, usize), f64>> {
        let mut sources = BTreeMap::new();
        for (p, n, w) in collect_white_noise_sources(&self.soa, &self.x, temp) {
            *sources.entry((p, n)).or_default() += w;
        }
        for d in &mut self.soa.ext.osdi {
            for (p, n, w) in d.eval_noise(&self.x, f)? {
                *sources.entry((p, n)).or_default() +=
                    w * noise_weight(&self.soa.parallel_weights, &d.name);
            }
        }
        Ok(sources)
    }
}
pub(super) struct Direction<'a> {
    param: &'a Param,
    /// G and C tangents, including the total OP shift.
    gc: Vec<Entry>,
    lines: Vec<LineTangent>,
    noise: Option<Box<(NoiseState, NoiseState)>>,
}

fn stamp_dc(
    t: &mut CompiledTopology,
    backend: &dyn ComputeBackend,
    x: &[f64],
) -> SimResult<Vec<f64>> {
    t.soa.is_transient = false;
    t.soa.update_sources_at_time(None);
    for &(idx, r) in &t.soa.rf_bias_stamps {
        t.soa.cond_buf[idx] = r;
    }
    NonlinearSolver::sync_device_voltages(t, x);
    backend.evaluate_devices(&mut t.soa, x)?;
    let mut rhs = vec![0.; x.len()];
    backend.stamp_jacobian(&t.soa, &mut t.jacobian, &mut rhs)?;
    Ok(rhs)
}

/// One DC tangent factorization shared across all circuit parameters and
/// frequencies. Re-evaluate the exact OP tangent because Newton may have
/// terminated using a cached (Shamanskii) factor from an earlier iterate.
pub(super) fn prepare<'a>(
    net: &Netlist,
    params: &'a [Param],
    base: &CompiledTopology,
    backend: &dyn ComputeBackend,
    solver: &mut AdaptiveSparseSolver,
    x: &[f64],
    noise: bool,
) -> SimResult<Vec<Direction<'a>>> {
    if params.is_empty() {
        return Ok(vec![]);
    }
    let mut op = base.clone();
    stamp_dc(&mut op, backend, x)?;
    let s = &op.soa;
    let mut directions = Vec::new();
    let mut factored = false;
    for p in params {
        let local = p.local() || matches!(p.kind, Kind::Parallel(_));
        let mut df = vec![0.; x.len()];
        let step = p.step();
        let mut trials = None;
        if local {
            let mut a = p.trial(net, s, step)?;
            let mut b = p.trial(net, s, -step)?;
            let ra = stamp_dc(&mut a, backend, x)?;
            let rb = stamp_dc(&mut b, backend, x)?;
            // dF = (dG)x - dI_Norton at fixed x.
            for (r, (a, b)) in ra.iter().zip(&rb).enumerate() {
                df[r] = b - a;
            }
            let (ja, jb) = (&a.jacobian, &b.jacobian);
            if ja.col_ptr != jb.col_ptr || ja.row_idx != jb.row_idx {
                return Err(crate::hb::bad(format!(
                    "{} changes device stamp pattern",
                    p.name
                )));
            }
            for (c, &v) in x.iter().enumerate() {
                for index in ja.col_ptr[c]..ja.col_ptr[c + 1] {
                    df[ja.row_idx[index]] += (ja.values[index] - jb.values[index]) * v;
                }
            }
            for d in &mut df {
                *d /= 2. * step;
            }
            trials = Some((a, b));
        } else {
            p.add_dc_source(s, &mut df);
            for (r, c, d) in p.matrix(net, s, 0.) {
                // In ordinary SP decks a port is ideal at bias unless it
                // closes a loop through a line. Test the actual DC stamp.
                if matches!(p.kind, Kind::Port(_))
                    && op
                        .jacobian
                        .find_value_index(r, c)
                        .is_none_or(|i| op.jacobian.values[i] == 0.)
                {
                    continue;
                }
                df[r] += d.re * x[c];
            }
        }
        let mut dx = vec![0.; x.len()];
        let shift = df.iter().any(|d| *d != 0.);
        if shift {
            for d in &mut df {
                *d = -*d;
            }
            if factored {
                solver.solve_cached(&df, &mut dx)?;
            } else {
                solver.factorize_and_solve(&op.jacobian, &df, &mut dx)?;
                factored = true;
            }
        }
        let mut dir = Direction {
            param: p,
            gc: vec![],
            lines: vec![],
            noise: None,
        };
        if local || shift {
            // Differentiate only the device constitutive laws along the
            // solved DC tangent. No perturbed circuit is iterated or solved.
            let (mut a, mut b) = trials.unwrap_or_else(|| (op.clone(), op.clone()));
            let bias = |h: f64| {
                x.iter()
                    .zip(&dx)
                    .map(|(x, d)| x + h * d)
                    .collect::<Vec<_>>()
            };
            let (xa, xb) = (bias(step), bias(-step));
            stamp_dc(&mut a, backend, &xa)?;
            stamp_dc(&mut b, backend, &xb)?;
            if matches!(p.kind, Kind::Wrapper(_)) {
                dir.lines = LineTangent::between(&a.soa, &b.soa, step);
            }
            let ga = ComplexAcSystem::device_stamps(&mut a, &xa, true)?;
            let gb = ComplexAcSystem::device_stamps(&mut b, &xb, true)?;
            for (c, (a, b)) in ga.iter().zip(&gb).enumerate() {
                for &r in a.keys().chain(b.keys()).collect::<BTreeSet<_>>() {
                    let d = (z(a.get(&r).copied().unwrap_or_default())
                        - z(b.get(&r).copied().unwrap_or_default()))
                        / (2. * step);
                    if d != Z::ZERO {
                        dir.gc.push((r, c, d));
                    }
                }
            }
            if noise {
                dir.noise = Some(Box::new((
                    NoiseState { soa: a.soa, x: xa },
                    NoiseState { soa: b.soa, x: xb },
                )));
            }
        }
        directions.push(dir);
    }
    Ok(directions)
}

impl Direction<'_> {
    /// Explicit dC term in C22. The two transfer terms use the separate
    /// forward solve, shared by every real parameter and EM coordinate.
    fn spectrum_gradient(
        &mut self,
        s: &Soa,
        lambda: &[c64],
        freq: f64,
        temp: f64,
    ) -> SimResult<f64> {
        let mut value = 0.;
        let p = self.param;
        if let Kind::R(i) = p.kind {
            value += 4. * temp / T0_NOISE_K
                * p.dg()
                * noise_weight(&s.parallel_weights, &s.res_names[i])
                * diff(lambda, (s.res_n_pos[i], s.res_n_neg[i])).norm_sqr();
        }
        if let Some(states) = &mut self.noise {
            let (a, b) = states.as_mut();
            let mut dw = a.sources(freq, temp)?;
            for (nodes, w) in b.sources(freq, temp)? {
                *dw.entry(nodes).or_default() -= w;
            }
            for (nodes, w) in dw {
                value +=
                    diff(lambda, nodes).norm_sqr() * w / (2. * p.step() * K_BOLTZMANN * T0_NOISE_K);
            }
            for block in &s.ext.touchstone_nports {
                let weight =
                    |state: &NoiseState| noise_weight(&state.soa.parallel_weights, &block.name);
                let delta = (weight(a) - weight(b)) / (2. * p.step());
                if delta == 0. {
                    continue;
                }
                let y = block.network.eval_y(freq);
                for (r, &u) in block.ports.iter().enumerate() {
                    for (c, &v) in block.ports.iter().enumerate() {
                        value += 4. * temp / T0_NOISE_K
                            * delta
                            * y[r * block.ports.len() + c].0
                            * (diff(lambda, u) * diff(lambda, v).conj()).re;
                    }
                }
            }
        }
        Ok(value)
    }
}

/// A generic real linear functional Re(sum(coeff * dS)), evaluated for
/// all Y blocks and requested parameter directions.
fn objective(
    value: f64,
    coeff: &[Z],
    em: &[NPortSAdjoint],
    ds: &BTreeMap<String, Vec<Pair>>,
) -> SpMetric {
    let d_phi_dp = ds
        .iter()
        .map(|(name, d)| {
            let sum = coeff.iter().zip(d).map(|(c, &d)| (c * z(d)).re).sum();
            (name.clone(), sum)
        })
        .collect();
    let d_phi_dy = em
        .iter()
        .map(|block| {
            let m = block.block_ports;
            let d_phi_dy = (0..m * m)
                .map(|k| {
                    let v = coeff
                        .iter()
                        .zip(&block.ds_dy)
                        .map(|(c, row)| c * z(row[k]))
                        .sum::<Z>();
                    [v.re, -v.im]
                })
                .collect();
            SpBlockGradient {
                name: block.name.clone(),
                block_ports: m,
                d_phi_dy,
            }
        })
        .collect();
    SpMetric {
        value,
        d_phi_dp,
        d_phi_dy,
    }
}

fn db_metric(
    index: usize,
    values: &[Pair],
    em: &[NPortSAdjoint],
    ds: &BTreeMap<String, Vec<Pair>>,
) -> Option<SpMetric> {
    let s = z(values[index]);
    if s == Z::ZERO {
        return None;
    }
    let mut c = vec![Z::ZERO; values.len()];
    c[index] = 2. * DB / s;
    Some(objective(20. * s.norm().log10(), &c, em, ds))
}

impl SpMetricAdjoints {
    pub(super) fn clear_pairs(&mut self) {
        for f in &mut self.frequencies {
            f.sdd_adjoints.clear();
            f.dsdd_dp.clear();
            f.metrics.retain(|name, _| !name.starts_with("sdd"));
        }
    }
    pub(super) fn set_pairs(&mut self, mm: &MixedMode, n: usize, em: &[Vec<NPortSAdjoint>]) {
        self.clear_pairs();
        let mut indices = Vec::new();
        let at = |r: usize, c: usize| (r - 1) * n + c - 1;
        for &(a, b) in &mm.pairs {
            for &(c, d) in &mm.pairs {
                indices.push([at(a, c), at(a, d), at(b, c), at(b, d)]);
            }
        }
        let transform = |[a, b, c, d]: [usize; 4], source: &dyn Fn(usize) -> Pair| {
            pair(0.5 * (z(source(a)) - z(source(b)) - z(source(c)) + z(source(d))))
        };
        for (i, f) in self.frequencies.iter_mut().enumerate() {
            for block in em.get(i).into_iter().flatten() {
                let m = block.block_ports;
                let ds_dy = indices
                    .iter()
                    .map(|&ix| {
                        (0..m * m)
                            .map(|k| transform(ix, &|j| block.ds_dy[j][k]))
                            .collect()
                    })
                    .collect();
                f.sdd_adjoints.push(NPortSAdjoint {
                    name: block.name.clone(),
                    block_ports: m,
                    ds_dy,
                });
            }
            for (key, s) in &f.ds_dp {
                f.dsdd_dp.insert(
                    key.clone(),
                    indices.iter().map(|&ix| transform(ix, &|j| s[j])).collect(),
                );
            }
            let m = mm.pairs.len();
            for k in 0..m * m {
                if let Some(metric) = db_metric(k, &mm.sdd[i], &f.sdd_adjoints, &f.dsdd_dp) {
                    f.metrics
                        .insert(format!("sdd{}{}_db", k / m + 1, k % m + 1), metric);
                }
            }
        }
    }
}

fn bilinear(lambda: &[c64], a: &[Entry], x: &[Pair]) -> Z {
    a.iter()
        .map(|&(r, c, d)| complex(lambda[r]) * d * z(x[c]))
        .sum()
}

/// d(c_q^T v)/d Re(Z0_q) for the outgoing-wave selector.
fn selector(port: Port, v: &[Pair]) -> Z {
    let (_, p, n, br, z0) = port;
    let norm = 0.5 / z0.re.sqrt();
    let b = (voltage(v, (p, n)) + complex(z0).conj() * z(v[br])) * norm;
    z(v[br]) * norm - b / (2. * z0.re)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn frequency(
    s: &Soa,
    ports: &[Port],
    x: &[Vec<Pair>],
    lambda: &[Vec<c64>],
    sm: &[Pair],
    em: &[NPortSAdjoint],
    f: f64,
    temp: f64,
    noise: Option<(f64, Vec<Pair>)>,
    dirs: &mut [Direction<'_>],
    net: Option<&Netlist>,
    k: Option<f64>,
    gain: Option<f64>,
    nf: Option<f64>,
) -> SimResult<SpFrequencyAdjoints> {
    let mut result = SpFrequencyAdjoints {
        freq_hz: f,
        ..Default::default()
    };
    let omega = std::f64::consts::TAU * f;
    let mut dc22 = BTreeMap::new();
    for dir in dirs {
        let p = dir.param;
        let mut a = if p.local() || matches!(p.kind, Kind::Parallel(_)) {
            vec![]
        } else {
            p.matrix(net.expect("parameter context"), s, omega)
        };
        for (i, line) in dir.lines.iter().enumerate() {
            line.stamp(&mut a, s, i, omega);
        }
        a.extend(
            dir.gc
                .iter()
                .map(|&(r, c, d)| (r, c, Z::new(d.re, omega * d.im))),
        );
        let reference = if let Kind::Port(i) = p.kind {
            (p.key == "z0").then_some(s.vsrc_branch_idx[i])
        } else {
            None
        };
        let mut ds = Vec::new();
        for (q, l) in lambda.iter().enumerate() {
            for (j, v) in x.iter().enumerate() {
                let mut d = -bilinear(l, &a, v);
                if reference == Some(ports[q].3) {
                    d += selector(ports[q], v);
                }
                if reference == Some(ports[j].3) {
                    d += complex(l[ports[j].3]) / ports[j].4.re.sqrt();
                }
                ds.push(pair(d));
            }
        }
        result.ds_dp.insert(p.name.clone(), ds);
        if let Some((_, transfer)) = &noise {
            let mut d = -bilinear(&lambda[1], &a, transfer);
            if reference == Some(ports[1].3) {
                d += selector(ports[1], transfer);
            }
            dc22.insert(
                p.name.clone(),
                2. * d.re + dir.spectrum_gradient(s, &lambda[1], f, temp)?,
            );
        }
    }
    if ports.len() != 2 {
        return Ok(result);
    }
    let ds = &result.ds_dp;
    let metrics = &mut result.metrics;
    for (i, key) in ["s11_db", "s12_db", "s21_db", "s22_db"].iter().enumerate() {
        if let Some(m) = db_metric(i, sm, em, ds) {
            metrics.insert((*key).into(), m);
        }
    }
    let (a, b, c, d) = (z(sm[0]), z(sm[1]), z(sm[2]), z(sm[3]));
    let delta = a * d - b * c;
    let denom = 2. * b.norm() * c.norm();
    let kval = k.unwrap();
    let mut dk = [Z::ZERO; 4];
    if kval.is_finite() && denom > 1e-30 {
        let v = delta.conj();
        dk = [
            2. * (v * d - a.conj()) / denom,
            -2. * v * c / denom - kval / b,
            -2. * v * b / denom - kval / c,
            2. * (v * a - d.conj()) / denom,
        ];
        metrics.insert("rollett_k".into(), objective(kval, &dk, em, ds));
    }
    // d log(K - sqrt(K^2-1)) = -dK/sqrt(K^2-1) on the MAG branch.
    // The branch point K=1 has no finite two-sided derivative.
    if kval != 1. {
        let mut coeff = [Z::ZERO; 4];
        if gain.unwrap() > -300. {
            if b.norm() > 1e-30 {
                coeff[1] = -DB / b;
                coeff[2] = DB / c;
                if kval.is_finite() && kval > 1. {
                    for (dst, d) in coeff.iter_mut().zip(dk) {
                        *dst -= DB * d / (kval * kval - 1.).sqrt();
                    }
                }
            } else {
                coeff[2] = 2. * DB / c;
            }
        }
        metrics.insert(
            "mag_msg_db".into(),
            objective(gain.unwrap(), &coeff, em, ds),
        );
    }
    if let Some((c22, transfer)) = noise {
        let power = c.norm_sqr().max(1e-30);
        let scale = if c22 > 0. { DB / (power + c22) } else { 0. };
        let mut coeff = [Z::ZERO; 4];
        if c.norm_sqr() > 1e-30 {
            coeff[2] = -2. * scale * c22 / c;
        }
        let mut metric = objective(nf.unwrap(), &coeff, em, ds);
        for (name, d) in &mut metric.d_phi_dp {
            *d += scale * dc22[name];
        }
        for (block, np) in metric.d_phi_dy.iter_mut().zip(&s.ext.touchstone_nports) {
            let twiss = 4. * temp / T0_NOISE_K * noise_weight(&s.parallel_weights, &np.name);
            for (r, &u) in np.ports.iter().enumerate() {
                let la = diff(&lambda[1], u);
                for (col, &v) in np.ports.iter().enumerate() {
                    let d = &mut block.d_phi_dy[r * block.block_ports + col];
                    let implicit = -2. * la * voltage(&transfer, v);
                    d[0] += scale * (implicit.re + twiss * (la * diff(&lambda[1], v).conj()).re);
                    d[1] -= scale * implicit.im;
                }
            }
        }
        metrics.insert("nf_db".into(), metric);
    }
    Ok(result)
}
