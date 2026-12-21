// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors
//! Shared RF parameter resolution and sparse fixed-state stamp derivatives.
#![deny(unsafe_code)]
use crate::{hb::bad, Simulator};
use num_complex::Complex64 as Z;
use rustspice_core::{
    compile_netlist, CompiledTopology, DeviceSoaBuffer as Soa, Netlist, SimResult, SourceWaveform,
};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) type Entry = (usize, usize, Z);
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Kind {
    R(usize),
    C(usize),
    L(usize),
    T(usize),
    V(usize),
    I(usize),
    Port(usize),
    Mos(usize),
    Diode(usize),
    Bjt(usize),
    Osdi(usize),
    Wrapper(usize),
    Parallel(usize),
}
use Kind::*;

#[derive(Debug)]
pub(crate) struct Param {
    pub name: String,
    pub key: String,
    pub kind: Kind,
    pub value: f64,
    scale: f64,
}

fn suffix(name: &str, alias: &str) -> bool {
    name.to_ascii_lowercase()
        .ends_with(&format!("_{}", alias.to_ascii_lowercase()))
}

impl Simulator {
    /// At integer subcircuit multiplicity, the ordinary reader expands copies
    /// with separate hidden states. Request its equivalent continuous CCCS
    /// representation before the primal solve, so dF/dm has fixed topology.
    pub(crate) fn rf_parameters(&mut self, specs: &[String]) -> SimResult<Vec<Param>> {
        let mut weighted = BTreeSet::new();
        for spec in specs {
            if let Some((name, key)) = spec.trim().rsplit_once('.') {
                if key.eq_ignore_ascii_case("m") {
                    for inst in &self.netlist.instance_pins {
                        if inst.name.eq_ignore_ascii_case(name)
                            && !inst.parameters.contains_key("m")
                        {
                            weighted.insert(inst.name.clone());
                        }
                    }
                }
            }
        }
        if !weighted.is_empty() {
            let hierarchy = self
                .netlist
                .hierarchy
                .as_ref()
                .ok_or_else(|| bad("missing hierarchy for parallel multiplicity"))?;
            let mut net = hierarchy.weighted(weighted)?;
            net.osdi_time_invariant = self.netlist.osdi_time_invariant;
            let mut sim = Self::from_netlist(net, self.backend.clone())?;
            sim.set_limits(self.nonlinear_solver.limits);
            sim.nonlinear_solver.options = self.nonlinear_solver.options;
            sim.transient_solver.options = self.transient_solver.options;
            *self = sim;
        }
        let mut params = BTreeMap::new();
        for spec in specs {
            let p = Param::resolve(&self.netlist, &self.topology.soa, spec.trim())?;
            params.entry(p.name.to_ascii_lowercase()).or_insert(p);
        }
        Ok(params.into_values().collect())
    }
}

impl Param {
    fn resolve(net: &Netlist, s: &Soa, spec: &str) -> SimResult<Self> {
        let unknown = || {
            bad(format!("unknown or unsupported RF adjoint parameter `{spec}` (expected DEV.PARAM on a real, continuous instance)"))
        };
        let (dev, key) = spec
            .rsplit_once('.')
            .filter(|(d, k)| !d.is_empty() && !k.is_empty())
            .ok_or_else(unknown)?;
        let key = key.to_ascii_lowercase();
        let k = key.as_str();
        let mut hits = Vec::new();
        let mut add = |name: &str, kind: Kind, value: f64, scale: f64| {
            if name.eq_ignore_ascii_case(dev) || suffix(name, dev) {
                hits.push((name.eq_ignore_ascii_case(dev), kind, value, scale));
            }
        };
        use rustspice_core::netlist::LinearKind;
        let tc = |kind, index, value| {
            net.linear_tc
                .iter()
                .find(|t| t.kind == kind && t.index == index && t.nominal != 0.)
                .map_or(1., |t| value / t.nominal)
        };
        let mult = |name: &str| net.folded_m.get(name).copied().unwrap_or(1.);
        for (i, r) in net.resistors.iter().enumerate() {
            let m = mult(&r.name);
            let factor = tc(LinearKind::R, i, r.resistance);
            if k == "r" || k == "m" {
                let dg = if rustspice_core::soa::resistance_is_floored(r.resistance) {
                    0.
                } else if k == "m" {
                    s.res_conductance[i] / m
                } else {
                    -s.res_conductance[i].powi(2) * factor / m
                };
                add(
                    &r.name,
                    R(i),
                    if k == "m" {
                        m
                    } else {
                        r.resistance * m / factor
                    },
                    dg,
                );
            }
        }
        for (i, c) in net.capacitors.iter().enumerate() {
            let m = mult(&c.name);
            let factor = tc(LinearKind::C, i, c.capacitance)
                * net.capacitor_scale.get(&c.name).copied().unwrap_or(1.);
            match k {
                "c" => add(&c.name, C(i), c.capacitance / m / factor, m * factor),
                "m" => add(&c.name, C(i), m, c.capacitance / m),
                _ => (),
            }
        }
        for (i, l) in net.inductors.iter().enumerate() {
            let m = mult(&l.name);
            let factor = tc(LinearKind::L, i, l.inductance);
            match k {
                "l" => add(&l.name, L(i), l.inductance * m / factor, factor / m),
                "m" => add(&l.name, L(i), m, -l.inductance / m),
                _ => (),
            }
        }
        for (i, t) in net.tlines.iter().enumerate() {
            match k {
                "z0" => add(&t.name, T(i), t.z0, 1.),
                "td" => add(&t.name, T(i), t.td, 1.),
                _ => (),
            }
        }
        for (i, v) in net.v_sources.iter().enumerate() {
            if k == "dc"
                && matches!(
                    v.waveform,
                    SourceWaveform::Dc(_) | SourceWaveform::Rf { .. }
                )
            {
                add(&v.name, V(i), v.waveform.dc_value(), 1.);
            } else if v.portnum.is_some() {
                if k == "z0" {
                    add(&v.name, Port(i), v.z0.re, 1.);
                }
                if let SourceWaveform::Rf { tones, .. } = &v.waveform {
                    if matches!(k, "dbm" | "phase" | "dbm2" | "phase2")
                        && tones.len() > usize::from(k.ends_with('2'))
                    {
                        add(&v.name, Port(i), 1., 1.);
                    }
                }
            }
        }
        for (i, src) in net.i_sources.iter().enumerate() {
            if k == "dc"
                && matches!(
                    src.waveform,
                    SourceWaveform::Dc(_) | SourceWaveform::Rf { .. }
                )
            {
                add(&src.name, I(i), src.waveform.dc_value(), 1.);
            }
        }
        for (i, m) in net.mosfets.iter().enumerate() {
            let model = &net.mosfet_models[&m.model];
            match k {
                "w" => add(&m.name, Mos(i), m.w.unwrap_or(model.w_default), 1.),
                "l" => add(&m.name, Mos(i), m.l.unwrap_or(model.l_default), 1.),
                "m" => add(&m.name, Mos(i), m.m, 1.),
                _ => (),
            }
        }
        for (i, d) in net.diodes.iter().enumerate() {
            let m = mult(&d.name);
            let model = &net.diode_models[&d.model];
            match k {
                "area" => add(&d.name, Diode(i), d.area / m, m),
                "m" => add(&d.name, Diode(i), m, d.area / m),
                "is" => add(&d.name, Diode(i), model.is, 1.),
                "n" => add(&d.name, Diode(i), model.n, 1.),
                _ => (),
            }
        }
        for (i, b) in net.bjts.iter().enumerate() {
            let m = mult(&b.name);
            match k {
                "area" => add(&b.name, Bjt(i), b.area / m, m),
                "m" => add(&b.name, Bjt(i), m, b.area / m),
                _ => (),
            }
        }
        for (i, d) in net.osdi_devices.iter().enumerate() {
            if !d.name.eq_ignore_ascii_case(dev) && !suffix(&d.name, dev) {
                continue;
            }
            let Some(runtime) = s.ext.osdi.iter().find(|r| r.name == d.name) else {
                continue;
            };
            let field = if k == "m" { "$mfactor" } else { k };
            if let Some(value) = runtime.real_instance_parameter(field) {
                add(&d.name, Osdi(i), if k == "m" { d.m } else { value }, 1.);
            }
        }
        // A declared wrapper parameter drives all specialized model cards
        // and parasitics. Prefer it to a same-named child parameter.
        for (i, inst) in net.instance_pins.iter().enumerate() {
            if inst.name.eq_ignore_ascii_case(dev) {
                if let Some(&v) = inst.parameters.get(k) {
                    add(&inst.name, Wrapper(i), v, 1.);
                } else if k == "m" {
                    add(&inst.name, Parallel(i), inst.multiplier, 1.);
                }
            }
        }
        if hits.is_empty() {
            for (i, inst) in net.instance_pins.iter().enumerate() {
                if suffix(dev, &inst.name)
                    && net
                        .osdi_devices
                        .iter()
                        .any(|d| d.name.eq_ignore_ascii_case(dev))
                {
                    if let Some(&v) = inst.parameters.get(k) {
                        hits.push((true, Wrapper(i), v, 1.));
                    }
                }
            }
        }
        if hits.iter().any(|h| h.0) {
            hits.retain(|h| h.0);
        }
        if hits.len() > 1 {
            return Err(bad(format!(
                "ambiguous RF adjoint parameter `{spec}`, specify the full flattened instance name"
            )));
        }
        let (_, kind, value, scale) = hits.pop().ok_or_else(unknown)?;
        let name = format!("{dev}.{}", if k == "nx" { "Nx" } else { k });
        Ok(Self {
            name,
            key,
            kind,
            value,
            scale,
        })
    }
    pub fn dg(&self) -> f64 {
        self.scale
    }
    pub fn local(&self) -> bool {
        matches!(self.kind, Mos(_) | Diode(_) | Bjt(_) | Osdi(_) | Wrapper(_))
    }
    pub fn step(&self) -> f64 {
        if self.value == 0. {
            1e-6
        } else {
            self.value.abs() * 1e-5
        }
    }
    /// Re-evaluate only device stamps, at fixed state. Neither setup nor
    /// evaluation here constructs a circuit solver or computes an OP.
    pub fn trial(&self, net: &Netlist, base: &Soa, delta: f64) -> SimResult<CompiledTopology> {
        let v = self.value + delta;
        let mut n = if let Wrapper(i) | Parallel(i) = self.kind {
            let inst = &net.instance_pins[i];
            net.hierarchy
                .as_ref()
                .ok_or_else(|| bad("missing parameter scope"))?
                .with_parameter(&inst.name, &self.key, v)?
        } else {
            net.clone()
        };
        match self.kind {
            Mos(i) => {
                let d = &mut n.mosfets[i];
                match self.key.as_str() {
                    "w" => d.w = Some(v),
                    "l" => d.l = Some(v),
                    _ => d.m = v,
                }
            }
            Diode(i) => {
                let d = &mut n.diodes[i];
                match self.key.as_str() {
                    "is" | "n" => {
                        let mut model = n.diode_models[&d.model].clone();
                        if self.key == "is" {
                            model.is = v;
                        } else {
                            model.n = v;
                        }
                        d.model = format!("#adjoint-{}", d.name);
                        n.diode_models.insert(d.model.clone(), model);
                    }
                    _ => {
                        d.area += delta * self.scale;
                        if self.key == "m" {
                            d.pj *= v / self.value;
                        }
                    }
                }
            }
            Bjt(i) => n.bjts[i].area += delta * self.scale,
            Osdi(i) => {
                let d = &mut n.osdi_devices[i];
                if self.key == "m" {
                    d.m = v;
                } else {
                    d.params.insert(self.key.clone(), v);
                }
            }
            Wrapper(_) | Parallel(_) => (),
            _ => unreachable!(),
        }
        n.osdi_time_invariant = net.osdi_time_invariant;
        if let Some(temp) = net.temp.filter(|_| n.temp != net.temp) {
            n.set_temperature(temp)?;
        }
        let trial = compile_netlist(&n)?;
        let s = &trial.soa;
        if s.node_names != base.node_names
            || s.mna_dim != base.mna_dim
            || s.vsrc_names != base.vsrc_names
            || s.ind_names != base.ind_names
            || s.ctl_names != base.ctl_names
            || s.ext.tlines.len() != base.ext.tlines.len()
            || s.ext.tlines.iter().zip(&base.ext.tlines).any(|(a, b)| {
                (
                    a.name.as_str(),
                    a.p1_pos,
                    a.p1_neg,
                    a.p2_pos,
                    a.p2_neg,
                    a.br1,
                    a.br2,
                ) != (
                    b.name.as_str(),
                    b.p1_pos,
                    b.p1_neg,
                    b.p2_pos,
                    b.p2_neg,
                    b.br1,
                    b.br2,
                )
            })
        {
            return Err(bad(format!(
                "{} changes device topology, derivative undefined",
                self.name
            )));
        }
        Ok(trial)
    }

    /// Sparse d(G+jωC)/dp for linear stamps. Port impedance overrides
    /// in HB are handled by the caller.
    pub fn matrix(&self, net: &Netlist, s: &Soa, omega: f64) -> Vec<Entry> {
        let mut a = Vec::new();
        let mut two = |p: usize, n: usize, v: Z| {
            for (r, sign) in [(p, 1.), (n, -1.)] {
                for (c, t) in [(p, 1.), (n, -1.)] {
                    if r != 0 && c != 0 {
                        a.push((r - 1, c - 1, v * sign * t));
                    }
                }
            }
        };
        match self.kind {
            R(i) => two(s.res_n_pos[i], s.res_n_neg[i], self.scale.into()),
            C(i) => two(s.cap_n_pos[i], s.cap_n_neg[i], Z::I * omega * self.scale),
            L(i) => {
                let br = s.ind_branch_idx[i];
                a.push((br, br, -Z::I * omega * self.scale));
                for mu in &s.ext.mutual {
                    if mu.ind_a == i || mu.ind_b == i {
                        let (u, v) = (s.ind_branch_idx[mu.ind_a], s.ind_branch_idx[mu.ind_b]);
                        let z = -Z::I * omega * mu.m * (0.5 * self.scale / s.ind_inductance[i]);
                        a.extend([(u, v, z), (v, u, z)]);
                    }
                }
            }
            Port(i) if self.key == "z0" => {
                let br = s.vsrc_branch_idx[i];
                a.push((br, br, -Z::ONE));
            }
            Parallel(i) => {
                let suffix = format!("_{}", net.instance_pins[i].name);
                for f in &net.cccs {
                    if f.name.starts_with("F#copy") && f.name.ends_with(&suffix) {
                        let br = s.vsrc_branch_idx[s
                            .vsrc_names
                            .iter()
                            .position(|v| v.eq_ignore_ascii_case(&f.control))
                            .unwrap()];
                        for (node, sign) in [(f.n_pos, 1.), (f.n_neg, -1.)] {
                            if node != 0 {
                                a.push((node - 1, br, Z::from(sign)));
                            }
                        }
                    }
                }
            }
            T(i) => {
                let (dz, dt) = if self.key == "td" { (0., 1.) } else { (1., 0.) };
                LineTangent { dz, dt }.stamp(&mut a, s, i, omega);
            }
            _ => (),
        }
        a
    }

    pub fn add_dc_source(&self, s: &Soa, f: &mut [f64]) {
        match self.kind {
            V(i) => f[s.vsrc_branch_idx[i]] -= 1.,
            I(i) => {
                for (node, sign) in [(s.isrc_n_pos[i], 1.), (s.isrc_n_neg[i], -1.)] {
                    if node != 0 {
                        f[node - 1] += sign;
                    }
                }
            }
            _ => (),
        }
    }
}

/// A wrapper can drive several line impedances and delays. Their DC
/// stamps are shorts, so ordinary fixed-state current and charge buffers
/// contain no information about these frequency-dependent terms.
pub(crate) struct LineTangent {
    pub dz: f64,
    pub dt: f64,
}
impl LineTangent {
    pub fn between(a: &Soa, b: &Soa, step: f64) -> Vec<Self> {
        a.ext
            .tlines
            .iter()
            .zip(&b.ext.tlines)
            .map(|(a, b)| Self {
                dz: (a.z0 - b.z0) / (2. * step),
                dt: (a.td - b.td) / (2. * step),
            })
            .collect()
    }

    pub fn stamp(&self, a: &mut Vec<Entry>, s: &Soa, i: usize, omega: f64) {
        if omega == 0. || (self.dz == 0. && self.dt == 0.) {
            return;
        }
        let t = &s.ext.tlines[i];
        let (sn, cs) = (omega * t.td).sin_cos();
        let (dt, dz) = (omega * self.dt, self.dz);
        for (node, sign) in [(t.p2_pos, 1.), (t.p2_neg, -1.)] {
            if node != 0 {
                a.push((t.br1, node - 1, Z::from(sign * sn * dt)));
                a.push((
                    t.br2,
                    node - 1,
                    Z::I * sign * (sn * dz / t.z0 - cs * dt) / t.z0,
                ));
            }
        }
        a.push((t.br1, t.br2, Z::I * (sn * dz + t.z0 * cs * dt)));
        a.push((t.br2, t.br2, Z::from(-sn * dt)));
    }
}
