// SPDX-License-Identifier: Apache-2.0
//! Electrical and thermal safe operating area monitoring.
#![deny(unsafe_code)]
use crate::DeviceSoaBuffer;
use serde::Serialize;

#[derive(Clone, Debug, Serialize)]
pub struct Violation {
    pub device: String,
    pub model: String,
    pub rule: String,
    pub severity: &'static str,
    pub measured: f64,
    pub limit: f64,
    pub unit: &'static str,
    pub phase_deg_or_time_s: f64,
}

pub fn max_dt(s: &DeviceSoaBuffer, rows: &[Vec<f64>]) -> Option<f64> {
    let mut thermal = s
        .node_names
        .iter()
        .enumerate()
        .skip(1)
        .filter(|(_, name)| name.to_lowercase().ends_with(".t"))
        .map(|(id, _)| id)
        .collect::<Vec<_>>();
    thermal.extend(s.ext.osdi.iter().filter_map(|dev| dev.vbic_thermal_node()));
    thermal
        .iter()
        .flat_map(|&node| rows.iter().map(move |x| x[node - 1]))
        .reduce(f64::max)
}

use crate::{Netlist, SimError, SimResult};
use std::collections::BTreeMap;
type Rules = BTreeMap<String, f64>;
#[derive(Default, Debug)]
pub struct Limits(BTreeMap<String, Rules>);
impl Limits {
    pub fn from_toml(text: &str) -> Result<Self, String> {
        let value: toml::Value = toml::from_str(text).map_err(|e| format!("SOA limits: {e}"))?;
        let models = value
            .get("models")
            .unwrap_or(&value)
            .as_table()
            .ok_or("expected SOA model tables")?;
        let mut result = Self::default();
        for (model, table) in models {
            let mut limits = Rules::new();
            for (key, value) in table.as_table().ok_or("expected per-model SOA table")? {
                let Some(v) = value
                    .as_float()
                    .or_else(|| value.as_integer().map(|n| n as f64))
                    .filter(|n| *n > 0. && n.is_finite())
                else {
                    return Err(format!("invalid SOA threshold {model}.{key}"));
                };
                if !matches!(
                    key.as_str(),
                    "area_um2"
                        | "jc_max_ma_per_um2"
                        | "ic_max"
                        | "id_max"
                        | "vce_max"
                        | "vce_error"
                        | "vbe_max"
                        | "vgs_max"
                        | "vds_max"
                        | "v_max"
                        | "dt_max"
                ) {
                    return Err(format!("unknown SOA rule {model}.{key}"));
                }
                limits.insert(key.clone(), v);
            }
            result.0.insert(model.to_lowercase(), limits);
        }
        if result.0.is_empty() {
            return Err("empty SOA rules".into());
        }
        Ok(result)
    }
    pub fn preset(name: &str) -> Result<Self, String> {
        match name {
            "ihp-sg13g2" => Self::from_toml(include_str!("ihp-sg13g2.soa.toml")),
            _ => Err(format!("unknown SOA preset {name}")),
        }
    }
    pub fn overlay(&mut self, other: Self) {
        for (k, v) in other.0 {
            self.0.entry(k).or_default().extend(v)
        }
    }

    pub fn inspect(
        &self,
        net: &Netlist,
        backend: &dyn crate::ComputeBackend,
        s: &DeviceSoaBuffer,
        rows: &[Vec<f64>],
        axis: &[f64],
    ) -> SimResult<Vec<Violation>> {
        if rows.len() != axis.len() || rows.iter().any(|r| r.len() != s.mna_dim) {
            return Err(SimError::TopologyError("invalid SOA waveform".into()));
        }
        let mut results = Vec::new();
        let mut mos_state = None;
        let mut probes = Vec::new();
        for instance in &net.instance_pins {
            if self.0.contains_key(&instance.model) {
                let pins = instance
                    .pins
                    .iter()
                    .map(|name| s.find_node(name))
                    .collect::<Vec<_>>();
                let thermal = s.find_node(&format!("{}.t", instance.name));
                probes.push((&instance.name, &instance.model, pins, thermal));
            }
        }
        for d in &net.osdi_devices {
            if self.0.contains_key(&d.model) {
                let thermal = d.nodes.get(4).copied();
                probes.push((
                    &d.name,
                    &d.model,
                    d.nodes.iter().copied().map(Some).collect(),
                    thermal,
                ));
            }
        }
        for b in &net.bjts {
            probes.push((
                &b.name,
                &b.model,
                vec![Some(b.n_collector), Some(b.n_base), Some(b.n_emitter)],
                None,
            ))
        }
        for m in &net.mosfets {
            probes.push((
                &m.name,
                &m.model,
                vec![Some(m.n_drain), Some(m.n_gate), Some(m.n_source)],
                None,
            ))
        }
        for (name, model, pins, thermal) in probes {
            let Some(rules) = self.0.get(&model.to_ascii_lowercase()) else {
                continue;
            };
            let device = s.ext.osdi.iter().find(|d| {
                d.name.eq_ignore_ascii_case(name)
                    || d.name
                        .to_lowercase()
                        .ends_with(&format!("_{}", name.to_lowercase()))
            });
            let thermal = thermal.or_else(|| device.and_then(|d| d.vbic_thermal_node()));
            let mut osdi = device.cloned();
            let mos = s
                .mos_names
                .iter()
                .position(|m| m.eq_ignore_ascii_case(name));
            let native = s
                .ext
                .bjts
                .iter()
                .find(|b| b.name.eq_ignore_ascii_case(name));
            for (key, &limit) in rules {
                let unit = match key.as_str() {
                    "area_um2" => continue,
                    "jc_max_ma_per_um2" => "mA/um2",
                    "ic_max" | "id_max" => "A",
                    "dt_max" => "K",
                    _ => "V",
                };
                let mut worst: Option<(f64, f64)> = None;
                for (x, &t) in rows.iter().zip(axis) {
                    let terminal = |i: usize| {
                        pins.get(i)
                            .copied()
                            .flatten()
                            .map(|n| DeviceSoaBuffer::node_voltage(x, n))
                            .ok_or_else(|| {
                                SimError::TopologyError(format!("{name}: missing pin for {key}"))
                            })
                    };
                    let measured = match key.as_str() {
                        "dt_max" => {
                            let Some(id) = thermal else { continue };
                            DeviceSoaBuffer::node_voltage(x, id)
                        }
                        "jc_max_ma_per_um2" | "ic_max" | "id_max" => {
                            let current = if let Some(d) = osdi.as_mut() {
                                d.terminal_current(x, 0)?.abs()
                            } else if let Some(b) = native {
                                b.dc_currents(x, s.temp_vt).0.abs()
                            } else if let Some(i) = mos {
                                let eval = mos_state.get_or_insert_with(|| s.clone());
                                backend.evaluate_devices(eval, x)?;
                                eval.mos_id[i].abs()
                            } else {
                                return Err(SimError::TopologyError(format!(
                                    "{name}: missing collector/drain current evaluator"
                                )));
                            };
                            if key == "jc_max_ma_per_um2" {
                                let area = rules
                                    .get("area_um2")
                                    .copied()
                                    .or_else(|| {
                                        net.bjts.iter().find(|b| b.name == *name).map(|b| b.area)
                                    })
                                    .ok_or_else(|| {
                                        SimError::TopologyError(format!(
                                            "{name}: jc_max_ma_per_um2 needs area_um2"
                                        ))
                                    })?;
                                1e3 * current / area
                            } else {
                                current
                            }
                        }
                        "v_max" => (terminal(0)? - terminal(1)?).abs(),
                        "vgs_max" | "vbe_max" => (terminal(1)? - terminal(2)?).abs(),
                        _ => (terminal(0)? - terminal(2)?).abs(),
                    };
                    if measured > limit && worst.is_none_or(|(m, _)| measured > m) {
                        worst = Some((measured, t))
                    }
                }
                if let Some((measured, t)) = worst {
                    let warning = key == "vce_max" && rules.contains_key("vce_error");
                    if warning && measured > rules["vce_error"] {
                        continue;
                    }
                    results.push(Violation {
                        device: name.clone(),
                        model: model.clone(),
                        rule: key.clone(),
                        severity: if warning { "warning" } else { "error" },
                        measured,
                        limit,
                        unit,
                        phase_deg_or_time_s: t,
                    });
                }
            }
        }
        Ok(results)
    }
}
