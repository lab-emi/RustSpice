// SPDX-License-Identifier: Apache-2.0
//! SPICE measurements on real traces and complex spectra.
#![deny(unsafe_code)]
use super::*;
use num_complex::Complex64 as Z;
use rf::Error;
use rustspice_core::expr;
use serde_json::json;
use std::collections::BTreeMap;
use std::f64::consts::TAU;
use sweep::interpolate;

type Columns = BTreeMap<String, Vec<Z>>;

fn constant(sim: &Simulator, stats: &RunStats, expr: &str) -> Result<f64, Error> {
    let locals = stats
        .measurements
        .iter()
        .map(|(k, &v)| (k.clone(), v))
        .collect();
    Ok(expr::eval(
        expr,
        expr::Scope {
            globals: &sim.netlist.params,
            locals: Some(&locals),
            funcs: &Default::default(),
        },
    )?)
}

fn trace(name: &str, columns: &Columns, n: usize, complex: bool) -> Result<Vec<f64>, Error> {
    let mut name = expr::unwrap_delimiters(name);
    let mut mode = if complex { "mag" } else { "real" };
    for f in ["mag", "abs", "db", "phase", "ph", "real", "imag"] {
        if let Some(inner) = name
            .strip_prefix(f)
            .and_then(|v| v.strip_prefix('('))
            .and_then(|v| v.strip_suffix(')'))
        {
            name = inner;
            mode = f;
            break;
        }
    }
    let alias;
    if let Some((func, node)) = name.split_once('(') {
        if let Some(suffix) = func.strip_prefix('v').filter(|s| !s.is_empty()) {
            mode = match suffix {
                "m" => "mag",
                "p" => "phase",
                "db" => "db",
                "r" => "real",
                "i" => "imag",
                _ => return Err(format!("unknown probe {func}").into()),
            };
            alias = format!("v({node}");
            name = &alias;
        }
    }
    let zero = vec![Z::ZERO; n];
    let col = |key: &str| {
        if matches!(key, "v(0)" | "v(gnd)") {
            Some(&zero)
        } else {
            columns.get(key)
        }
    };
    let (a, b) = if let Some((p, m)) = name
        .strip_prefix("v(")
        .and_then(|s| s.strip_suffix(')'))
        .and_then(|s| s.split_once(','))
    {
        (col(&format!("v({p})")), col(&format!("v({m})")))
    } else {
        (col(name), Some(&zero))
    };
    let (Some(a), Some(b)) = (a, b) else {
        return Err(format!("unknown measurement vector {name}").into());
    };
    Ok(a.iter()
        .zip(b)
        .map(|(a, b)| {
            let z = a - b;
            match mode {
                "mag" | "abs" => z.norm(),
                "phase" | "ph" => z.arg().to_degrees(),
                "db" => 20. * z.norm().log10(),
                "imag" => z.im,
                _ => z.re,
            }
        })
        .collect())
}

fn clipped(axis: &[f64], y: &[f64], lo: f64, hi: f64) -> Result<Vec<(f64, f64)>, Error> {
    if lo > hi {
        return Err("invalid measurement window".into());
    }
    let mut pairs = vec![(lo, interpolate(axis, y, lo)?)];
    pairs.extend(
        axis.iter()
            .copied()
            .zip(y.iter().copied())
            .filter(|(t, _)| *t > lo && *t < hi),
    );
    if hi > lo {
        pairs.push((hi, interpolate(axis, y, hi)?));
    }
    Ok(pairs)
}
fn reduce(op: &str, pairs: &[(f64, f64)]) -> Result<f64, Error> {
    let min = pairs.iter().map(|p| p.1).fold(f64::INFINITY, f64::min);
    let max = pairs.iter().map(|p| p.1).fold(f64::NEG_INFINITY, f64::max);
    Ok(match op {
        "max" => max,
        "min" => min,
        "pp" => max - min,
        "rms" | "avg" => {
            let mut integral = 0.;
            for p in pairs.windows(2) {
                let [(t, a), (u, b)] = [p[0], p[1]];
                integral += (u - t)
                    * if op == "avg" {
                        (a + b) / 2.
                    } else {
                        (a * a + a * b + b * b) / 3.
                    };
            }
            if pairs.len() == 1 {
                return Ok(if op == "avg" { min } else { min.abs() });
            }
            let mean = integral / (pairs.last().unwrap().0 - pairs[0].0);
            if op == "avg" {
                mean
            } else {
                mean.max(0.).sqrt()
            }
        }
        _ => return Err(format!("unsupported .meas operator {op}").into()),
    })
}

struct Dataset<'a> {
    kind: &'a str,
    axis: &'a [f64],
    columns: Columns,
    complex: bool,
    sim: &'a Simulator,
}
impl Dataset<'_> {
    /// Resolve voltage and branch probes first, then use the same scalar
    /// arithmetic as .param at each sample. Single probes take the fast path.
    fn signal(&self, src: &str) -> Result<Vec<f64>, Error> {
        let n = self.axis.len();
        if let Ok(v) = trace(src, &self.columns, n, self.complex) {
            return Ok(v);
        }
        let mut rest = expr::unwrap_delimiters(src);
        let mut formula = String::new();
        let mut vectors = Vec::new();
        while !rest.is_empty() {
            if let Some((at, _)) = rest.match_indices('(').next() {
                let func = &rest[..at];
                let begin = func
                    .rfind(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .map_or(0, |i| i + func[i..].chars().next().unwrap().len_utf8());
                if matches!(
                    &func[begin..],
                    "v" | "i" | "s" | "vm" | "vdb" | "vp" | "vr" | "vi"
                ) {
                    let end = rest[at..].find(')').ok_or("unfinished probe")? + at + 1;
                    let values = trace(&rest[begin..end], &self.columns, n, self.complex)?;
                    let key = format!("probe{}", vectors.len());
                    formula.push_str(&func[..begin]);
                    formula.push_str(&key);
                    vectors.push((key, values));
                    rest = &rest[end..];
                } else {
                    formula.push_str(&rest[..=at]);
                    rest = &rest[at + 1..];
                }
            } else {
                formula.push_str(rest);
                break;
            }
        }
        let mut bindings = self.sim.netlist.params.clone();
        let funcs = Default::default();
        (0..n)
            .map(|k| {
                for (key, v) in &vectors {
                    bindings.insert(key.clone(), v[k]);
                }
                Ok(expr::eval(
                    &formula,
                    expr::Scope {
                        globals: &bindings,
                        locals: None,
                        funcs: &funcs,
                    },
                )?)
            })
            .collect()
    }

    fn measure(&self, stats: &RunStats, tokens: &[&str]) -> Result<f64, Error> {
        let [op, name, args @ ..] = tokens else {
            return Err("expected .meas operator and expression".into());
        };
        let val = |v: &str| constant(self.sim, stats, v);
        if *op == "param" {
            return val(&tokens[1..].join(" "));
        }
        let probe = |s: &str| self.signal(s);
        if self.axis.is_empty() {
            return Err("empty analysis axis".into());
        }
        let y = probe(name)?;
        let axis = self.axis;
        let mut lo = axis[0];
        let mut hi = axis[axis.len() - 1];
        let mut at = None;
        let mut when = None;
        let mut edge = "cross";
        let mut nth = 1;
        let mut args = args.iter();
        while let Some(&v) = args.next() {
            if v == "when" {
                when = Some(*args.next().ok_or("missing .meas WHEN predicate")?);
                continue;
            }
            let (key, value) = v.split_once('=').ok_or("expected measurement key=value")?;
            match key {
                "from" | "td" => lo = lo.max(val(value)?),
                "to" => hi = hi.min(val(value)?),
                "at" => at = Some(val(value)?),
                "cross" | "rise" | "fall" => {
                    edge = key;
                    nth = if value == "last" {
                        usize::MAX
                    } else {
                        value.parse()?
                    };
                }
                _ => return Err(format!("unsupported .meas field {key}").into()),
            }
        }
        if *op == "find" {
            if let Some(x) = at {
                return interpolate(axis, &y, x);
            }
            let (lhs, rhs) = when
                .and_then(|s| s.split_once('='))
                .ok_or("FIND requires AT or WHEN probe=value")?;
            let mut diff = probe(lhs)?;
            if let Ok(value) = val(rhs) {
                for v in &mut diff {
                    *v -= value
                }
            } else {
                for (v, w) in diff.iter_mut().zip(probe(rhs)?) {
                    *v -= w
                }
            }
            let mut last = None;
            let mut i = 0;
            for pair in clipped(axis, &diff, lo, hi)?.windows(2) {
                let ((t, a), (u, b)) = (pair[0], pair[1]);
                if (a < 0. && b >= 0. && edge != "fall") || (a > 0. && b <= 0. && edge != "rise") {
                    let x = t - a * (u - t) / (b - a);
                    last = Some(x);
                    i += 1;
                    if i == nth {
                        break;
                    }
                }
            }
            if nth != usize::MAX && nth != i {
                return Err("requested WHEN crossing not reached".into());
            }
            return interpolate(axis, &y, last.ok_or("no matching WHEN crossing")?);
        }
        reduce(op, &clipped(axis, &y, lo, hi)?)
    }
    fn run(&self, stats: &mut RunStats, quiet: bool) -> Result<(), Error> {
        for card in &self.sim.netlist.rf.meas {
            let text = card
                .replace(" =", "=")
                .replace("= ", "=")
                .replace("param=", "param ");
            let v = text.split_whitespace().collect::<Vec<_>>();
            let [_, analysis, name, tokens @ ..] = v.as_slice() else {
                return Err("invalid .meas card".into());
            };
            if *analysis != self.kind {
                continue;
            }
            let result = self
                .measure(stats, tokens)
                .map_err(|e| format!("{card}: {e}"))?;
            if !result.is_finite() {
                return Err(format!("nonfinite measurement {name}").into());
            }
            if !quiet {
                println!("[.meas {}] {name} = {result:.12e}", self.kind)
            }
            stats.measurements.insert((*name).into(), result);
        }
        self.four_only(stats, quiet)
    }
    fn four_only(&self, stats: &mut RunStats, quiet: bool) -> Result<(), Error> {
        if self.complex || self.kind == "dc" {
            return Ok(());
        }
        for card in &self.sim.netlist.rf.four {
            let args = card.split_whitespace().collect::<Vec<_>>();
            let [_, fund, probes @ ..] = args.as_slice() else {
                return Err("missing .four frequency".into());
            };
            let f = constant(self.sim, stats, fund)?;
            if f <= 0. || probes.is_empty() {
                return Err("expected .four frequency expression ...".into());
            }
            let stop = *self.axis.last().ok_or("empty signal")?;
            for &name in probes {
                let y = self.signal(name)?;
                let n = 4096;
                let start = stop - 1. / f;
                let samples = (0..n)
                    .map(|i| {
                        let t = start + i as f64 / (n as f64 * f);
                        interpolate(self.axis, &y, t).map(|v| (t, v))
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let dc = samples.iter().map(|v| v.1).sum::<f64>() / n as f64;
                let mut harmonics = Vec::new();
                let mut fundamental = 0.;
                let mut phase0 = 0.;
                let mut distortion = 0.;
                for k in 1..=9 {
                    let z = samples
                        .iter()
                        .map(|&(t, v)| Z::from_polar(v, -TAU * f * k as f64 * t))
                        .sum::<Z>()
                        * (2. / n as f64);
                    let mag = z.norm();
                    let phase = (z.arg().to_degrees() + 270.).rem_euclid(360.) - 180.;
                    if k == 1 {
                        fundamental = mag;
                        phase0 = phase;
                    } else {
                        distortion += mag * mag;
                    }
                    let norm_mag = (fundamental > 0.).then(|| mag / fundamental);
                    let norm_phase = (phase - phase0 * k as f64 + 180.).rem_euclid(360.) - 180.;
                    harmonics.push(json!({"order":k,"mag":mag,"phase_deg":phase,"norm_mag":norm_mag,"norm_phase_deg":norm_phase}));
                }
                let thd = (fundamental > 0.).then(|| 100. * distortion.sqrt() / fundamental);
                if !quiet {
                    println!(
                        "[.four {}] {name} DC={dc:.9e} THD={} %",
                        self.kind,
                        json!(thd)
                    );
                    println!("order     magnitude      phase (deg)    normalized magnitude    normalized phase (deg)");
                    for v in &harmonics {
                        println!(
                            "{:>5} {:>15.8e} {:>14.6} {:>22.8e} {:>24.6}",
                            v["order"],
                            v["mag"].as_f64().unwrap(),
                            v["phase_deg"].as_f64().unwrap(),
                            v["norm_mag"].as_f64().unwrap_or(f64::NAN),
                            v["norm_phase_deg"].as_f64().unwrap()
                        );
                    }
                }
                stats.fourier.push(json!({"analysis":self.kind,"expr":name,"fund_hz":f,"dc":dc,"thd_pct":thd,"harmonics":harmonics}));
            }
        }
        Ok(())
    }
}
pub fn real(
    sim: &Simulator,
    stats: &mut RunStats,
    quiet: bool,
    kind: &str,
    axis: &[f64],
    rows: &[Vec<f64>],
) -> Result<(), Error> {
    if sim.netlist.rf.four.is_empty() && sim.netlist.rf.meas.is_empty() {
        return Ok(());
    }
    let (labels, idx) = mna_labels(sim);
    let mut axis = axis.to_vec();
    let mut columns: Columns = labels
        .into_iter()
        .zip(idx)
        .map(|(key, i)| (key, rows.iter().map(|r| Z::new(r[i], 0.)).collect()))
        .collect();
    if axis.first() > axis.last() {
        axis.reverse();
        for v in columns.values_mut() {
            v.reverse()
        }
    }
    if axis.is_empty() || axis.windows(2).any(|s| s[1] <= s[0]) {
        return Err("measurements require a nonempty monotone axis".into());
    }
    Dataset {
        sim,
        columns,
        kind,
        axis: &axis,
        complex: false,
    }
    .run(stats, quiet)
}

pub fn ac(
    sim: &Simulator,
    stats: &mut RunStats,
    quiet: bool,
    data: &rustspice_solver::AcResult,
) -> Result<(), Error> {
    if sim.netlist.rf.meas.is_empty() {
        return Ok(());
    }
    let (labels, idx) = mna_labels(sim);
    let columns = labels
        .into_iter()
        .zip(idx)
        .map(|(key, i)| {
            (
                key,
                data.solutions
                    .iter()
                    .map(|r| Z::new(r[i].0, r[i].1))
                    .collect(),
            )
        })
        .collect();
    Dataset {
        sim,
        columns,
        kind: "ac",
        axis: &data.frequencies,
        complex: true,
    }
    .run(stats, quiet)
}
pub fn sp(
    sim: &Simulator,
    stats: &mut RunStats,
    quiet: bool,
    data: &rustspice_solver::SpResult,
) -> Result<(), Error> {
    if sim.netlist.rf.meas.is_empty() {
        return Ok(());
    }
    let mut columns = Columns::new();
    let n = data.num_ports;
    for r in 1..=n {
        for c in 1..=n {
            let v: Vec<_> = data
                .s_matrices
                .iter()
                .map(|m| {
                    let (a, b) = m[(r - 1) * n + c - 1];
                    Z::new(a, b)
                })
                .collect();
            columns.insert(format!("s({r},{c})"), v.clone());
            columns.insert(format!("s{r}{c}"), v);
        }
    }
    Dataset {
        sim,
        columns,
        kind: "sp",
        axis: &data.frequencies,
        complex: true,
    }
    .run(stats, quiet)
}
pub fn spectrum(
    sim: &Simulator,
    stats: &mut RunStats,
    quiet: bool,
    kind: &str,
    data: &rustspice_solver::hb::Spectrum,
) -> Result<(), Error> {
    if sim.netlist.rf.meas.is_empty() && sim.netlist.rf.four.is_empty() {
        return Ok(());
    }
    let mut columns = Columns::new();
    for (prefix, series) in [("v", &data.node_phasors), ("i", &data.branch_phasors)] {
        for (name, z) in series {
            columns.insert(
                format!("{prefix}({})", name.to_lowercase()),
                z.iter().map(|v| Z::new(v[0], v[1])).collect(),
            );
        }
    }
    let axis = data.harmonics.iter().map(|h| h.freq_hz).collect::<Vec<_>>();
    if kind == "hb" {
        Dataset {
            sim,
            columns: columns.clone(),
            kind,
            axis: &axis,
            complex: true,
        }
        .run(stats, quiet)?;
        if sim.netlist.rf.four.is_empty() {
            return Ok(());
        }
        if data.tones_hz.len() != 1 {
            return Err(".four requires a periodic single-tone solution".into());
        }
        // Resynthesize on a fine uniform grid, so harmonic amplitudes do
        // not suffer the first-order hold droop of the coarse HB grid.
        let times = (0..=4096)
            .map(|i| i as f64 / (4096. * data.tones_hz[0]))
            .collect::<Vec<_>>();
        for values in columns.values_mut() {
            *values = times
                .iter()
                .map(|t| {
                    Z::new(
                        values
                            .iter()
                            .zip(&axis)
                            .map(|(v, f)| (*v * Z::from_polar(1., TAU * f * t)).re)
                            .sum(),
                        0.,
                    )
                })
                .collect();
        }
        Dataset {
            sim,
            columns,
            kind,
            axis: &times,
            complex: false,
        }
        .four_only(stats, quiet)
    } else {
        real(sim, stats, quiet, kind, &data.times, &data.samples)
    }
}
