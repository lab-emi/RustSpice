// SPDX-License-Identifier: Apache-2.0
//! Deterministic Smith grids and stepped netlist evaluation. The standalone
//! simulator emits the public RF sweep wire format without a suite dependency.
#![deny(unsafe_code)]
use super::*;
use rayon::prelude::*;
use rf::{Error, Options};
use rustspice_core::{
    rf::{Pull, Tone},
    watchdog::Limits,
    Netlist, SourceWaveform,
};
use rustspice_solver::hb::{impedance, Spectrum};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::f64::consts::TAU;
use std::path::Path;

type Gamma = [f64; 2];
fn grid(p: &Pull) -> Result<Vec<Gamma>, Error> {
    if p.rings * p.ring_pts > 100_000 {
        return Err("excessive pull grid".into());
    }
    let mut points = vec![p.center];
    for r in 1..=p.rings {
        let radius = p.radius * r as f64 / p.rings as f64;
        if radius == 0. {
            continue;
        }
        for i in 0..p.ring_pts {
            let (s, c) = (TAU * i as f64 / p.ring_pts as f64).sin_cos();
            let z = [p.center[0] + radius * c, p.center[1] + radius * s];
            if z[0].hypot(z[1]) <= 1. + 1e-14 {
                points.push(z)
            }
        }
    }
    Ok(points)
}
fn distance(a: Gamma, b: Gamma) -> f64 {
    (a[0] - b[0]).hypot(a[1] - b[1])
}

fn tune(net: &mut Netlist, p: &Pull, gamma: Gamma, power: Option<f64>) -> Result<(), Error> {
    let port = net
        .v_sources
        .iter_mut()
        .find(|s| s.portnum == Some(p.port))
        .ok_or("unknown pull port")?;
    if p.source && !matches!(port.waveform, SourceWaveform::Rf { .. }) {
        return Err(".sourcepull requires an excited RF port".into());
    }
    if let Some(hb) = &net.rf.hb {
        if p.harmonic > hb.nharm[0] || p.harmonic > hb.maxorder {
            return Err("pull harmonic outside HB basis".into());
        }
        if p.freq.is_some_and(|f| (f - hb.tones[0]).abs() > 1e-10 * f) {
            return Err("pull frequency differs from .hb fund".into());
        }
    } else if p.harmonic != 1 {
        return Err("harmonic pull requires .hb".into());
    }
    let z = impedance(port.z0, gamma);
    let source_tuned = p.source && p.harmonic == 1;
    if source_tuned || net.rf.hb.is_none() {
        if !z.is_finite() || z.re <= 0. {
            return Err("source and transient pulls require positive finite resistance".into());
        }
        if let SourceWaveform::Rf { tones, .. } = &mut port.waveform {
            for tone in tones {
                tone.peak *= (z.re / port.z0.re).sqrt();
            }
        }
        if net.rf.hb.is_none() {
            port.z0 = z
        }
    }
    if net.rf.hb.is_some() {
        let load = net.rf.ports.entry(port.name.clone()).or_default();
        load.z.remove(&p.harmonic);
        load.gamma.insert(p.harmonic, gamma);
    }
    if let Some(dbm) = power {
        let src = net
            .v_sources
            .iter_mut()
            .find(|s| {
                (!p.source || s.portnum == Some(p.port))
                    && matches!(s.waveform, SourceWaveform::Rf { .. })
            })
            .ok_or("sweep_pin requires a driven P port")?;
        if let SourceWaveform::Rf { tones, .. } = &mut src.waveform {
            let r = if source_tuned { z.re } else { src.z0.re };
            tones[0].peak = Tone::amplitude(r, dbm);
        }
    }
    Ok(())
}

pub fn interpolate(axis: &[f64], y: &[f64], t: f64) -> Result<f64, Error> {
    if axis.is_empty() || axis.len() != y.len() {
        return Err("missing measurement samples".into());
    }
    let i = axis.partition_point(|v| *v < t);
    if i == 0 || i == axis.len() {
        let k = i.min(axis.len() - 1);
        if (axis[k] - t).abs() <= 1e-10 * axis.last().unwrap().abs().max(axis[0].abs()) {
            return Ok(y[k]);
        }
        return Err(format!("measurement point {t} outside analysis interval").into());
    }
    let h = axis[i] - axis[i - 1];
    if h <= 0. {
        return Err("non-monotone measurement axis".into());
    }
    Ok(y[i - 1] + (y[i] - y[i - 1]) * (t - axis[i - 1]) / h)
}
fn fallback(sim: &mut Simulator) -> Result<Spectrum, Error> {
    let fund = sim
        .netlist
        .rf
        .pull
        .as_ref()
        .and_then(|p| p.freq)
        .or_else(|| {
            sim.netlist
                .v_sources
                .iter()
                .find_map(|s| match &s.waveform {
                    SourceWaveform::Rf { tones, .. } => Some(tones[0].freq),
                    SourceWaveform::Sin { freq, .. } => Some(*freq),
                    _ => None,
                })
        })
        .ok_or("missing pull frequency")?;
    let spec = sim
        .netlist
        .analyses
        .iter()
        .find_map(|cmd| match *cmd {
            AnalysisCmd::Tran {
                tstep,
                tstop,
                tstart,
                tmax,
                uic,
            } => Some(TranSpec {
                tstep,
                tstop,
                tstart,
                tmax,
                uic,
            }),
            _ => None,
        })
        .unwrap_or_else(|| TranSpec::new(1. / (fund * 256.), 128. / fund));
    let tran = sim.run_transient_spec(&spec)?;
    let start = spec.tstop - 1. / fund;
    let n = sim.topology.soa.mna_dim;
    let mut rows = vec![vec![0.; n]; 513];
    for col in 0..n {
        let values = tran.waveforms.iter().map(|r| r[col]).collect::<Vec<_>>();
        for (i, row) in rows.iter_mut().enumerate() {
            row[col] = interpolate(&tran.time_points, &values, start + i as f64 / (512. * fund))?;
        }
    }
    Ok(sim.period_spectrum(fund, start, rows, "rustspice.tran.v1", "tran")?)
}

fn metrics(v: &mut Value, spectrum: &Spectrum) {
    let s = &spectrum.summary;
    for (name, value) in [
        ("pin_dbm", s.pin_dbm),
        ("pout_dbm", s.pout_dbm),
        ("pin_delivered_dbm", s.pin_delivered_dbm),
        ("gain_db", s.gain_db),
        ("gt_db", s.gt_db),
        ("gp_db", s.gp_db),
        ("pdc_w", s.pdc_w),
        ("de_pct", s.de_pct),
        ("pae_pct", s.pae_pct),
        ("am_pm_deg", s.am_pm_deg),
        ("imd3_dbc", s.imd3_dbc),
        ("max_dt_k", s.max_dt_k),
    ] {
        if name == "pin_dbm" && v.get(name).is_some() && spectrum.tones_hz.len() == 1 {
            continue;
        }
        if let Some(val) = value {
            v[name] = json!(val)
        }
    }
    v["freq_hz"] = json!(spectrum.tones_hz[0]);
    v["soa_violations"] = json!(spectrum.soa_violations);
    if let Some(load) = spectrum.ports.iter().find(|p| !p.driven) {
        let harm=spectrum.harmonics.iter().skip(1).filter(|h|h.orders.get(1).is_none_or(|&b|b==0)).filter_map(|h|Some(json!({"order":h.orders[0],"pout_dbm":load.harmonics_dbm[h.index]?,"phase_deg":load.voltage[h.index].arg().to_degrees()}))).collect::<Vec<_>>();
        v["harmonics"] = json!(harm);
    }
}
fn optimum(points: &[Value], gammas: &[Gamma]) -> Value {
    let mut opt = json!({});
    for (metric, key) in [
        ("pae_pct", "pae"),
        ("pout_dbm", "pout"),
        ("gain_db", "gain"),
    ] {
        let mut best = None;
        for (i, p) in points.iter().enumerate() {
            if let Some(value) = p[metric].as_f64() {
                if best.is_none_or(|b| value > b) {
                    best = Some(value);
                    opt[format!("max_{metric}")] = json!(value);
                    opt[format!("gamma_opt_{key}")] = json!(gammas[i % gammas.len()]);
                }
            }
        }
    }
    opt
}
fn coordinate(point: &mut Value, p: &Pull, gamma: Value) {
    if p.harmonic != 1 {
        point["gamma_harmonics"] = json!({p.harmonic.to_string():gamma});
    } else if p.source {
        point["gamma_source"] = gamma
    } else {
        point["gamma_load"] = gamma
    }
}

struct Point {
    data: Value,
    stats: RunStats,
    solution: Option<Vec<f64>>,
    failure: Option<String>,
}
pub struct Sweep<'a> {
    pub path: &'a Path,
    pub osdi: &'a [PathBuf],
    pub limits: &'a ResourceLimits,
    pub options: &'a Options,
    pub soa: Option<&'a Limits>,
    pub strict: bool,
}
impl Sweep<'_> {
    pub fn run(&self, base: &Simulator, stats: &mut RunStats, quiet: bool) -> Result<u64, Error> {
        let rf = &base.netlist.rf;
        let mut axes = json!({"params":{}});
        let mut gamma = vec![[0., 0.]];
        let mut steps = vec![BTreeMap::new()];
        let mut kind = "param_step";
        let f0 = rf
            .hb
            .as_ref()
            .map(|h| h.tones[0])
            .or_else(|| rf.pss.as_ref().map(|p| p.fund))
            .or_else(|| rf.pull.as_ref().and_then(|p| p.freq))
            .unwrap_or(0.);
        axes["freq_hz"] = json!([f0]);
        for step in &rf.steps {
            if steps.len().saturating_mul(step.values.len()) > 100_000 {
                return Err("excessive nested step count".into());
            }
            match step.name.as_str() {
                "pin_dbm" => {
                    axes["pin_dbm"] = json!(step.values);
                    kind = "power_sweep"
                }
                "temp" => axes["temp_c"] = json!(step.values),
                name => axes["params"][name] = json!(step.values),
            }
            if steps[0].contains_key(&step.name) {
                return Err("duplicate step parameter".into());
            }
            steps = steps
                .into_iter()
                .flat_map(|point| {
                    step.values.iter().map(move |&x| {
                        let mut next = point.clone();
                        next.insert(step.name.clone(), x);
                        next
                    })
                })
                .collect();
        }
        let mut powers = vec![None];
        if let Some(p) = &rf.pull {
            gamma = grid(p)?;
            kind = if p.source { "source_pull" } else { "load_pull" };
            coordinate(&mut axes, p, json!(gamma));
            if !p.powers.is_empty() {
                if axes.get("pin_dbm").is_some() {
                    return Err("choose .step PIN_DBM or sweep_pin".into());
                }
                axes["pin_dbm"] = json!(p.powers);
                powers = p.powers.iter().copied().map(Some).collect();
            }
        }
        let total = steps
            .len()
            .saturating_mul(powers.len())
            .saturating_mul(gamma.len());
        self.limits
            .check_points("rf_sweep", total as f64, base.topology.soa.mna_dim * 16)?;
        if total > 100_000 {
            return Err("RF sweep exceeds 100000 operating points".into());
        }
        let mut points = Vec::new();
        let text = rustspice_core::include::decode_deck(&fs::read(self.path)?)?;
        let mut previous = None;
        let mut failed = 0;
        for mut params in steps {
            let temp = params.remove("temp");
            let mut deck = rustspice_core::netlist::parse_point(
                &text,
                Some(self.path),
                self.limits,
                self.osdi,
                &params,
            )?;
            if self.strict
                && deck
                    .diagnostics
                    .iter()
                    .any(|d| d.severity == Severity::Warning)
            {
                return Err("reader warning at sweep point".into());
            }
            if let Some(t) = temp {
                deck.set_temperature(t)?;
            }
            let step_pin = params.remove("pin_dbm");
            for &power in &powers {
                let mut neighbors: Vec<(Gamma, Vec<f64>)> = Vec::new();
                // Solve a ring from its nearest converged inner neighbours.
                // Keep both the continuation path and the reduction order
                // independent of worker scheduling.
                let center = gamma[0];
                let backend = &base.backend;
                let tran_options = base.transient_solver.options;
                for ring in gamma.chunk_by(|a, b| {
                    let r = distance(center, *a);
                    (r - distance(center, *b)).abs() <= 1e-12 * r
                }) {
                    let solve = |&z: &Gamma| -> Result<Point, Error> {
                        let mut stats = RunStats::default();
                        let mut net = deck.clone();
                        let mut pt = json!({"freq_hz":f0,"params":params,"converged":true});
                        if let Some(temp) = temp {
                            pt["temp_c"] = json!(temp)
                        }
                        if let Some(pin) = power.or(step_pin) {
                            pt["pin_dbm"] = json!(pin)
                        }
                        if let Some(p) = &rf.pull {
                            coordinate(&mut pt, p, json!(z));
                            tune(&mut net, p, z, power)?;
                        }
                        let mut sim = Simulator::from_netlist(net, backend.clone())?;
                        sim.set_limits(*self.limits);
                        sim.transient_solver.options = tran_options;
                        let warm = neighbors
                            .iter()
                            .min_by(|a, b| distance(z, a.0).total_cmp(&distance(z, b.0)))
                            .map(|(_, x)| x.as_slice())
                            .or(previous.as_deref());
                        let result = if let Some(spec) = sim.netlist.rf.hb.clone() {
                            sim.run_hb(&spec, warm, self.options.hb_gmres_threshold)
                                .map_err(|e| Box::new(e) as Error)
                        } else if let Some(spec) = sim.netlist.rf.pss.clone() {
                            sim.run_pss(&spec).map_err(|e| Box::new(e) as Error)
                        } else if rf.pull.is_some()
                            || sim
                                .netlist
                                .analyses
                                .iter()
                                .any(|v| matches!(v, AnalysisCmd::Tran { .. }))
                        {
                            fallback(&mut sim)
                        } else {
                            let op = sim.run_dc_op()?;
                            if let Some(limits) = self.soa {
                                rf::inspect(&sim, limits, &mut stats, &[op.solution], &[0.])?;
                                pt["soa_violations"] = json!(stats.soa_violations);
                            }
                            return Ok(Point {
                                data: pt,
                                stats,
                                solution: None,
                                failure: None,
                            });
                        };
                        match result {
                            Ok(mut spectrum) => {
                                rf::check_spectrum(&sim, &mut spectrum, self.soa, &mut stats)?;
                                metrics(&mut pt, &spectrum);
                                Ok(Point {
                                    data: pt,
                                    stats,
                                    solution: Some(spectrum.solution),
                                    failure: None,
                                })
                            }
                            Err(e)
                                if matches!(
                                    e.downcast_ref::<rustspice_core::SimError>(),
                                    Some(rustspice_core::SimError::ConvergenceFailure { .. })
                                ) =>
                            {
                                pt["converged"] = json!(false);
                                Ok(Point {
                                    data: pt,
                                    stats,
                                    solution: None,
                                    failure: Some(e.to_string()),
                                })
                            }
                            Err(e) => Err(e),
                        }
                    };
                    let solved = ring
                        .par_iter()
                        .map(|z| solve(z).map_err(|e| e.to_string()))
                        .collect::<Vec<_>>();
                    for (&z, point) in ring.iter().zip(solved) {
                        let point = point?;
                        if let Some(e) = point.failure {
                            failed += 1;
                            eprintln!("warning: RF sweep point {} failed: {e}", points.len());
                        }
                        if let Some(x) = point.solution {
                            if neighbors.is_empty() {
                                previous = Some(x.clone());
                            }
                            neighbors.push((z, x));
                        }
                        if let Some(dt) = point.stats.max_dt_k {
                            stats.max_dt_k = Some(stats.max_dt_k.map_or(dt, |x| x.max(dt)));
                        }
                        stats.soa_violations.extend(point.stats.soa_violations);
                        points.push(point.data);
                    }
                }
            }
        }
        let mut document = json!({"schema":"rusteda.rf-sweep.v1","kind":kind,"design":base.netlist.title,"axes":axes,"artifact_digests":{}});
        if let Some(pdk) = &self.options.soa_pdk {
            document["pdk"] = json!(pdk)
        }
        if rf.pull.is_some() {
            document["optimum"] = optimum(&points, &gamma);
        }
        document["points"] = Value::Array(points);
        rf::write(self.options.sweep_json.as_ref(), &document)?;
        if !quiet {
            println!(
                "[{kind}] {total} points, {failed} unconverged, optimum {}",
                document["optimum"]
            )
        }
        if failed == total {
            return Err("no RF sweep point converged".into());
        }
        Ok(total as u64)
    }
}
