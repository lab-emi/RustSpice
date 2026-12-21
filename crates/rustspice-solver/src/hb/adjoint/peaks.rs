// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors
//! Sampled envelope derivatives on the HB phase grid.
#![deny(unsafe_code)]
use super::*;

struct Probe {
    name: String,
    nodes: [usize; 3],
    bipolar: bool,
}

fn devices(sim: &Simulator) -> Vec<Probe> {
    let net = &sim.netlist;
    let mut out = Vec::new();
    for q in &net.bjts {
        out.push(Probe {
            name: q.name.clone(),
            nodes: [q.n_collector, q.n_base, q.n_emitter],
            bipolar: true,
        });
    }
    for m in &net.mosfets {
        out.push(Probe {
            name: m.name.clone(),
            nodes: [m.n_drain, m.n_gate, m.n_source],
            bipolar: false,
        });
    }
    for d in &net.osdi_devices {
        let module = net.osdi_models[&d.model].module_name.to_ascii_lowercase();
        let bipolar = module.contains("vbic")
            || module.contains("bjt")
            || module.contains("hicum")
            || d.name.to_ascii_lowercase().starts_with('q');
        if d.nodes.len() >= 3
            && (bipolar
                || d.name.to_ascii_lowercase().starts_with('m')
                || module.contains("psp")
                || module.contains("bsim"))
        {
            out.push(Probe {
                name: d.name.clone(),
                nodes: [d.nodes[0], d.nodes[1], d.nodes[2]],
                bipolar,
            });
        }
    }
    out
}

fn peak(
    g: &Grid,
    data: &Spectrum,
    params: &[Param],
    probes: &[(String, usize, usize)],
    absolute: bool,
) -> Option<Seed> {
    // Exclude the repeated closing sample in a periodic spectrum.
    let mut best: Option<(f64, &String, usize, usize, usize, f64)> = None;
    let mut tied = false;
    for (name, p, n) in probes {
        for (t, x) in data.samples[..g.count].iter().enumerate() {
            let v = Soa::node_voltage(x, *p) - Soa::node_voltage(x, *n);
            let value = if absolute { v.abs() } else { v };
            if let Some((prev, ..)) = best {
                let tol = 1e-12 * f64::max(1., value.abs());
                if (value - prev).abs() <= tol {
                    tied = true;
                    continue;
                }
                if value < prev {
                    continue;
                }
            }
            tied = false;
            best = Some((
                value,
                name,
                *p,
                *n,
                t,
                if absolute { v.signum() } else { 1. },
            ));
        }
    }
    let (value, name, p, n, t, sign) = best?;
    let mut seed = Seed::new(g, params);
    seed.value = value;
    seed.peak_info = Some(PeakInfo {
        device: name.clone(),
        peak_sample_idx: t,
        tied_peak: tied,
    });
    for h in &g.harmonics {
        let phase = h.orders[0] as f64 * (t % g.n1) as f64 / g.n1 as f64
            + h.orders.get(1).copied().unwrap_or_default() as f64 * (t / g.n1) as f64 / g.n2 as f64;
        seed.voltage(g, h, p, n, sign * Z::from_polar(1., -TAU * phase));
    }
    Some(seed)
}

pub(super) fn append(
    seeds: &mut BTreeMap<String, Seed>,
    sim: &Simulator,
    g: &Grid,
    data: &Spectrum,
    params: &[Param],
    options: &AdjointOptions,
) -> SimResult<()> {
    let s = &sim.topology.soa;
    let mut thermal = BTreeMap::new();
    for (i, name) in s.node_names.iter().enumerate().skip(1) {
        if name.to_ascii_lowercase().ends_with(".t") {
            thermal.insert(i, name[..name.len() - 2].to_string());
        }
    }
    for d in &s.ext.osdi {
        if let Some(i) = d.vbic_thermal_node() {
            thermal.entry(i).or_insert_with(|| d.name.clone());
        }
    }
    let temperatures = thermal
        .into_iter()
        .map(|(i, name)| (name, i, 0))
        .collect::<Vec<_>>();
    if let Some(seed) = peak(g, data, params, &temperatures, false) {
        seeds.insert("max_dt_k".into(), seed);
    }
    let devices = devices(sim);
    for (name, bipolar) in [("vce_pk", true), ("vds_pk", false)] {
        let probes = devices
            .iter()
            .filter(|p| p.bipolar == bipolar)
            .map(|p| (p.name.clone(), p.nodes[0], p.nodes[2]))
            .collect::<Vec<_>>();
        if let Some(seed) = peak(g, data, params, &probes, true) {
            seeds.insert(name.into(), seed);
        }
    }
    for spec in &options.peaks {
        let invalid = || {
            bad(format!(
                "unknown or ambiguous HB peak `{spec}`, expected DEV.vce, DEV.vbe or DEV.vds"
            ))
        };
        let (name, key) = spec.trim().rsplit_once('.').ok_or_else(invalid)?;
        let key = key.to_ascii_lowercase();
        let (bipolar, lead) = match key.as_str() {
            "vce" => (true, 0),
            "vbe" => (true, 1),
            "vds" => (false, 0),
            _ => return Err(invalid()),
        };
        let suffix = format!("_{}", name.to_ascii_lowercase());
        let mut matches = devices.iter().filter(|d| {
            d.bipolar == bipolar
                && (d.name.eq_ignore_ascii_case(name)
                    || d.name.to_ascii_lowercase().ends_with(&suffix))
        });
        let d = matches.next().ok_or_else(invalid)?;
        if matches.next().is_some() {
            return Err(invalid());
        }
        let mut nodes = d.nodes;
        if let Some(wrapper) = sim
            .netlist
            .instance_pins
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(name))
        {
            for (dst, pin) in nodes.iter_mut().zip(&wrapper.pins) {
                *dst = s.find_node(pin).ok_or_else(invalid)?;
            }
        }
        let seed = peak(
            g,
            data,
            params,
            &[(name.into(), nodes[lead], nodes[2])],
            true,
        )
        .ok_or_else(invalid)?;
        seeds.insert(format!("{key}_pk:{name}"), seed);
    }
    Ok(())
}
