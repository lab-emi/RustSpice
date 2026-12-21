// SPDX-License-Identifier: Apache-2.0
//! RF deck options, separate from the legacy small-signal source syntax.
#![deny(unsafe_code)]

use crate::{netlist::port_z0, parse_spice_number};
use num_complex::Complex64 as Z;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path};

#[derive(Clone, Debug, PartialEq)]
pub struct InstancePins {
    pub name: String,
    pub model: String,
    pub pins: Vec<String>,
    /// Declared and resolved values before specialization of compact models.
    pub parameters: BTreeMap<String, f64>,
    pub multiplier: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Cards {
    pub hb: Option<Hb>,
    pub pss: Option<Pss>,
    pub ports: BTreeMap<String, Port>,
    pub steps: Vec<Step>,
    pub pull: Option<Pull>,
    pub four: Vec<String>,
    pub meas: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Tone {
    pub freq: f64,
    pub peak: f64,
    pub phase: f64,
}
impl Tone {
    pub fn at(&self, t: f64) -> f64 {
        self.peak * (std::f64::consts::TAU * self.freq * t + self.phase.to_radians()).sin()
    }
    pub fn amplitude(r: f64, dbm: f64) -> f64 {
        (8.0 * r * 1e-3 * 10f64.powf(dbm / 10.)).sqrt()
    }
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Port {
    pub z: BTreeMap<usize, [f64; 2]>,
    pub gamma: BTreeMap<usize, [f64; 2]>,
    pub file: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Hb {
    pub tones: Vec<f64>,
    pub nharm: Vec<usize>,
    pub maxorder: usize,
    pub oversample: usize,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pss {
    pub fund: f64,
    pub tstab: f64,
    pub maxiter: usize,
    pub reltol: f64,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Step {
    pub name: String,
    pub values: Vec<f64>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pull {
    pub source: bool,
    pub port: usize,
    pub freq: Option<f64>,
    pub center: [f64; 2],
    pub radius: f64,
    pub rings: usize,
    pub ring_pts: usize,
    pub harmonic: usize,
    pub powers: Vec<f64>,
}

type Fields = BTreeMap<String, String>;
fn number(v: &str) -> Result<f64, String> {
    parse_spice_number(v, &Default::default())
        .filter(|x| x.is_finite())
        .ok_or_else(|| format!("invalid RF value {v}"))
}
fn positive(v: &str) -> Result<f64, String> {
    number(v).and_then(|n| {
        if n > 0. {
            Ok(n)
        } else {
            Err(format!("expected a positive value, got {v}"))
        }
    })
}
fn count(v: &str) -> Result<usize, String> {
    v.parse()
        .ok()
        .filter(|n| (1..=65536).contains(n))
        .ok_or_else(|| format!("invalid count {v}"))
}
fn pair(v: &str) -> Result<[f64; 2], String> {
    let (a, b) = v
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .and_then(|s| s.split_once(','))
        .ok_or_else(|| format!("expected (real,imag), got {v}"))?;
    let z = [number(a)?, number(b)?];
    if z[0].hypot(z[1]) > 1. + 1e-12 {
        return Err(format!("non-passive gamma {v}"));
    }
    Ok(z)
}
fn split(v: &str) -> impl Iterator<Item = &str> {
    v.trim_matches(['(', ')']).split(',')
}
fn get(map: &mut Fields, key: &str, def: &str) -> String {
    map.remove(key).unwrap_or_else(|| def.into())
}
fn finish(map: &Fields) -> Result<(), String> {
    if map.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "unknown or incompatible RF fields: {:?}",
            map.keys()
        ))
    }
}
fn insert(map: &mut Fields, k: &str, v: &str) -> Result<(), String> {
    if v.is_empty() || map.insert(k.to_lowercase(), v.into()).is_some() {
        Err(format!("empty or repeated RF field {k}"))
    } else {
        Ok(())
    }
}
pub(crate) fn port_fields(tokens: &[&str]) -> Result<(String, Fields), String> {
    let mut extra = Fields::new();
    let mut rest = Vec::new();
    let joined = tokens.join(" ").replace(", ", ",");
    for token in joined.split_whitespace() {
        if let Some((key, value)) = token.split_once('=') {
            let key = key.to_lowercase();
            if matches!(
                key.as_str(),
                "type" | "freq" | "freq2" | "phase" | "phase2" | "dbm" | "dbm2" | "z_file"
            ) || key.starts_with("z_h")
                || key.starts_with("gamma_h")
            {
                insert(&mut extra, &key, value)?;
                continue;
            }
        }
        rest.push(token)
    }
    Ok((rest.join(" "), extra))
}
impl Port {
    pub(crate) fn parse(
        mut fields: Fields,
        z0: Z,
        params: &FxHashMap<String, f64>,
        dir: Option<&Path>,
    ) -> Result<(Self, Vec<Tone>), String> {
        let kind = get(&mut fields, "type", "dc").to_lowercase();
        let mut tones = Vec::new();
        let n = match kind.as_str() {
            "dc" => 0,
            "sine" => 1,
            "twotone" => 2,
            _ => return Err(format!("unknown port type {kind}")),
        };
        for suffix in ["", "2"].iter().take(n) {
            let mut field = |k: &str, def: &str| {
                let key = format!("{k}{suffix}");
                parse_spice_number(&get(&mut fields, &key, def), params)
                    .filter(|x| x.is_finite())
                    .ok_or_else(|| format!("invalid or missing port {key}"))
            };
            let freq = field("freq", "")?;
            if freq <= 0. {
                return Err("port frequency must be positive".into());
            }
            tones.push(Tone {
                freq,
                peak: Tone::amplitude(z0.re, field("dbm", "")?),
                phase: field("phase", "0")?,
            });
        }
        let mut port = Self::default();
        if let Some(file) = fields.remove("z_file") {
            port.file = Some(
                dir.unwrap_or(Path::new(""))
                    .join(file.trim_matches(['"', '\'']))
                    .to_string_lossy()
                    .into_owned(),
            )
        }
        for (k, v) in fields {
            if let Some(h) = k.strip_prefix("z_h") {
                let z = port_z0(&v.to_lowercase(), params)
                    .ok_or_else(|| format!("invalid harmonic load {v}"))?;
                port.z.insert(count(h)?, [z.re, z.im]);
            } else if let Some(h) = k.strip_prefix("gamma_h") {
                port.gamma.insert(count(h)?, pair(&v)?);
            } else {
                return Err(format!("incompatible port field {k}"));
            }
        }
        if port.z.keys().any(|h| port.gamma.contains_key(h)) {
            return Err("conflicting harmonic terminations".into());
        }
        Ok((port, tones))
    }
}
fn range(start: f64, stop: f64, step: f64) -> Result<Vec<f64>, String> {
    let n = (stop - start) / step;
    if !(0.0..100_000.).contains(&n) {
        return Err("invalid or excessive sweep range".into());
    }
    Ok((0..=(n + 1e-10).floor() as usize)
        .map(|i| start + step * i as f64)
        .collect())
}
impl Step {
    pub fn parse(line: &str) -> Result<Self, String> {
        let text = line.to_ascii_lowercase();
        let mut iter = text.split_whitespace().skip(1).peekable();
        let dec = iter.next_if_eq(&"dec").is_some();
        iter.next_if_eq(&"param");
        let name = iter.next().ok_or("missing step parameter")?.to_owned();
        let args = iter.collect::<Vec<_>>();
        let values = match args.as_slice() {
            ["list", v @ ..] if !dec && !v.is_empty() && v.len() <= 100000 => {
                v.iter().map(|x| number(x)).collect::<Result<_, _>>()?
            }
            [n, a, b] if dec => {
                let (n, a, b) = (count(n)? as f64, positive(a)?, positive(b)?);
                range(0., (b / a).log10(), 1. / n)?
                    .into_iter()
                    .map(|v| a * 10f64.powf(v))
                    .collect()
            }
            [a, b, s] if !dec => range(number(a)?, number(b)?, number(s)?)?,
            _ => return Err("expected .step param name start stop step, list or dec".into()),
        };
        Ok(Self { name, values })
    }
}
impl Cards {
    pub fn empty(&self) -> bool {
        self == &Self::default()
    }
    pub fn large_signal(&self) -> bool {
        self.hb.is_some() || self.pss.is_some() || !self.ports.is_empty() || self.pull.is_some()
    }
    pub(crate) fn parse(&mut self, line: &str) -> Result<(), String> {
        let s = line.to_lowercase().replace(", ", ",");
        let mut parts = s.split_whitespace();
        let name = parts.next().unwrap();
        match name {
            ".step" if self.steps.len() < 2 => {
                self.steps.push(Step::parse(line)?);
                return Ok(());
            }
            ".four" => {
                self.four.push(s);
                return Ok(());
            }
            ".measure" | ".meas" => {
                self.meas.push(s);
                return Ok(());
            }
            _ => {}
        }
        let mut map = Fields::new();
        for p in parts {
            let (k, v) = p
                .split_once('=')
                .ok_or_else(|| format!("expected key=value, got {p}"))?;
            insert(&mut map, k, v)?;
        }
        match name {
            ".hb" if self.hb.is_none() => {
                let tones = split(&get(&mut map, "fund", ""))
                    .map(positive)
                    .collect::<Result<Vec<_>, _>>()?;
                let nharm = split(&get(&mut map, "nharm", ""))
                    .map(count)
                    .collect::<Result<Vec<_>, _>>()?;
                if tones.len() != nharm.len() || tones.len() > 2 || nharm.iter().any(|&k| k > 1024)
                {
                    return Err("expected one or two matching fund/nharm entries, K <= 1024".into());
                }
                let maxorder = count(&get(
                    &mut map,
                    "maxorder",
                    &nharm.iter().sum::<usize>().to_string(),
                ))?;
                let oversample = count(&get(&mut map, "oversample", "2"))?;
                if oversample > 64 {
                    return Err("oversample must be <= 64".into());
                }
                self.hb = Some(Hb {
                    tones,
                    nharm,
                    maxorder,
                    oversample,
                });
            }
            ".pss" if self.pss.is_none() => {
                if get(&mut map, "method", "shooting") != "shooting" {
                    return Err("only shooting PSS is supported".into());
                }
                let fund = positive(&get(&mut map, "fund", ""))?;
                let tstab = number(&get(&mut map, "tstab", "0"))?;
                if tstab < 0. {
                    return Err("negative tstab".into());
                }
                self.pss = Some(Pss {
                    fund,
                    tstab,
                    maxiter: count(&get(&mut map, "maxiter", "15"))?,
                    reltol: positive(&get(&mut map, "reltol", "1e-7"))?,
                });
            }
            ".sourcepull" | ".loadpull" if self.pull.is_none() => {
                let v = positive(&get(&mut map, "vswr_max", "4"))?;
                let radius = map
                    .remove("radius")
                    .map(|x| number(&x))
                    .transpose()?
                    .unwrap_or((v - 1.) / (v + 1.));
                if !(0.0..=1.).contains(&radius) {
                    return Err("invalid Smith chart radius".into());
                }
                let powers = if let Some(raw) = map.remove("sweep_pin") {
                    let a = raw.split(':').map(number).collect::<Result<Vec<_>, _>>()?;
                    let [start, end, step] = a[..] else {
                        return Err("expected start:stop:step".into());
                    };
                    range(start, end, step)?
                } else {
                    Vec::new()
                };
                self.pull = Some(Pull {
                    source: name == ".sourcepull",
                    port: count(&get(&mut map, "port", ""))?,
                    freq: map.remove("freq").map(|x| positive(&x)).transpose()?,
                    center: pair(&get(&mut map, "center", "(0,0)"))?,
                    radius,
                    rings: count(&get(&mut map, "rings", "3"))?,
                    ring_pts: count(&get(&mut map, "ring_pts", "8"))?,
                    harmonic: count(&get(&mut map, "harmonic", "1"))?,
                    powers,
                });
            }
            _ => return Err(format!("duplicate or unsupported {name} card")),
        }
        finish(&map)
    }
}

/// A single specified reactance has no broadband realization without a
/// reference frequency. Use a series L or C that matches it at the first
/// drive tone. The companion is on the existing Thevenin branch, so the
/// public MNA row and branch indices do not change between analyses.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Series {
    pub source: usize,
    pub cond: usize,
    pub rhs: usize,
    pub inductive: bool,
    pub value: f64,
    pub history: [f64; 3],
    pub rate: f64,
}
impl Series {
    pub fn state(&self, s: &crate::DeviceSoaBuffer, x: &[f64]) -> (f64, f64) {
        let i = self.source;
        let current = x[s.vsrc_branch_idx[i]];
        let voltage = crate::DeviceSoaBuffer::node_voltage(x, s.vsrc_n_pos[i])
            - crate::DeviceSoaBuffer::node_voltage(x, s.vsrc_n_neg[i])
            - s.vsrc_z0[i] * current
            - s.vsrc_values[i];
        if self.inductive {
            (current, voltage)
        } else {
            (voltage, current)
        }
    }
    pub fn companion(&self, a0: f64, a1: f64, a2: f64, trap: bool) -> (f64, f64) {
        let scale = self.value * a0;
        let history = self.value * (a1 * self.history[0] + a2 * self.history[1])
            - if trap { self.rate } else { 0. };
        if self.inductive {
            (scale, history)
        } else {
            (1. / scale, -history / scale)
        }
    }
}
