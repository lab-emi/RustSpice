// SPDX-License-Identifier: Apache-2.0
//! Instantaneous MNA residual and charge derivatives. Subtract the same
//! reference conductance that is present in the frequency-domain blocks.
#![deny(unsafe_code)]
use super::*;
use crate::adjoint::parameters::{Kind, LineTangent, Param};
use rustspice_core::{CompiledTopology, ComputeBackend, DeviceSoaBuffer as Soa, OsdiRuntimeDevice};

pub type Entry = (usize, usize, Z);
pub struct Evaluator {
    topo: CompiledTopology,
    osdi: Vec<OsdiRuntimeDevice>,
    reference: Vec<f64>,
}

fn branch(q: &mut [f64], entries: &mut Vec<Entry>, p: usize, m: usize, charge: f64, c: f64) {
    for (r, sign) in [(p, 1.), (m, -1.)] {
        if r == 0 {
            continue;
        }
        q[r - 1] += sign * charge;
        for (col, s) in [(p, 1.), (m, -1.)] {
            if col != 0 && c != 0. {
                entries.push((r - 1, col - 1, Z::new(0., sign * s * c)))
            }
        }
    }
}

fn charges(soa: &Soa, x: &[f64], q: &mut [f64], entries: &mut Vec<Entry>) {
    let vt = soa.temp_vt;
    for i in 0..soa.diode_names.len() {
        let vd = soa.diode_vd[i];
        let (dep, cap) = rustspice_core::ext::depletion_charge(
            vd,
            soa.diode_cjo[i],
            soa.diode_vj[i],
            soa.diode_m[i],
            0.5,
        );
        let tt = soa.diode_tt[i];
        branch(
            q,
            entries,
            soa.diode_anode[i],
            soa.diode_cathode[i],
            dep + tt * (soa.diode_id[i] - vd * soa.gmin),
            cap + tt * (soa.diode_gd[i] - soa.gmin),
        );
    }
    for j in &soa.ext.junctions {
        if j.stores_charge() {
            let (v, c) = j.charge_at(j.voltage(x), vt);
            branch(q, entries, j.anode, j.cathode, v, c);
        }
    }
    for b in &soa.ext.bjts {
        if b.stores_charge() {
            let (vbe, vbc) = b.raw_voltages(x);
            let ((qe, ce), (qc, cc)) = b.charges_at(vbe, vbc, vt);
            branch(q, entries, b.base, b.emitter, b.polarity * qe, ce);
            branch(q, entries, b.base, b.collector, b.polarity * qc, cc);
            // The forward diffusion charge also depends on the BC bias.
            if b.tf > 0. {
                let h = 1e-6;
                let cross = ((b.charges_at(vbe, vbc + h, vt).0).0
                    - (b.charges_at(vbe, vbc - h, vt).0).0)
                    / (2. * h);
                for (r, s) in [(b.base, 1.), (b.emitter, -1.)] {
                    for (c, t) in [(b.base, 1.), (b.collector, -1.)] {
                        if r * c != 0 {
                            entries.push((r - 1, c - 1, Z::new(0., s * t * cross)))
                        }
                    }
                }
            }
        }
    }
    for f in &soa.ext.fets {
        if f.stores_charge() {
            let (vgs, vgd) = f.raw_voltages(x);
            let ((qs, cs), (qd, cd)) = f.charges_at(vgs, vgd);
            branch(q, entries, f.gate, f.source, f.polarity * qs, cs);
            branch(q, entries, f.gate, f.drain, f.polarity * qd, cd);
        }
    }
    for m in &soa.ext.meyer {
        // Meyer specifies incremental capacitances only. Integrate along
        // the straight voltage path from zero using Gauss quadrature.
        let pins = [m.gate, m.source, m.drain, m.bulk];
        let gate_charge = |v: &[f64]| {
            let mut work = v.to_vec();
            let mut c = [0.; 3];
            for (p, w) in [
                (0.0694318442, 0.1739274226),
                (0.3300094782, 0.3260725774),
                (0.6699905218, 0.3260725774),
                (0.9305681558, 0.1739274226),
            ] {
                for node in pins {
                    if node > 0 {
                        work[node - 1] = p * v[node - 1];
                    }
                }
                for (dst, cap) in c.iter_mut().zip(m.capacitances(&work)) {
                    *dst += w * cap;
                }
            }
            std::array::from_fn::<_, 3, _>(|k| {
                c[k] * (Soa::node_voltage(v, m.gate) - Soa::node_voltage(v, pins[k + 1]))
            })
        };
        let mut cols = pins.to_vec();
        cols.sort_unstable();
        cols.dedup();
        for (k, v) in gate_charge(x).into_iter().enumerate() {
            branch(q, entries, m.gate, pins[k + 1], v, 0.)
        }
        let mut work = x.to_vec();
        for col in cols.into_iter().filter(|&n| n > 0) {
            let h = 1e-6;
            work[col - 1] += h;
            let plus = gate_charge(&work);
            work[col - 1] -= 2. * h;
            let minus = gate_charge(&work);
            work[col - 1] = x[col - 1];
            for k in 0..3 {
                let c = (plus[k] - minus[k]) / (2. * h);
                for (r, s) in [(m.gate, 1.), (pins[k + 1], -1.)] {
                    if r > 0 {
                        entries.push((r - 1, col - 1, Z::new(0., s * c)))
                    }
                }
            }
        }
    }
}

impl Evaluator {
    pub fn new(mut topo: CompiledTopology) -> Self {
        topo.soa.is_transient = false;
        topo.soa.transient_g_scale = 0.;
        topo.soa.ext.snapshot_committed_state();
        let osdi = std::mem::take(&mut topo.soa.ext.osdi);
        let reference = topo.jacobian.values.clone();
        Self {
            topo,
            osdi,
            reference,
        }
    }
    pub fn sample(
        &mut self,
        backend: &dyn ComputeBackend,
        x: &[f64],
        time: f64,
    ) -> SimResult<(Vec<Z>, Vec<Entry>)> {
        let (q, mut entries) = self.stamps(backend, x, time)?;
        let s = &mut self.topo.soa;
        let jac = &mut self.topo.jacobian;
        let mut rhs = vec![0.; x.len()];
        backend.stamp_jacobian(s, jac, &mut rhs)?;
        let mut iq: Vec<_> = rhs.iter().zip(q).map(|(&i, q)| Z::new(-i, q)).collect();
        for (c, &v) in x.iter().enumerate() {
            for j in jac.col_ptr[c]..jac.col_ptr[c + 1] {
                let g = jac.values[j] - self.reference[j];
                if g != 0. {
                    let r = jac.row_idx[j];
                    iq[r].re += g * v;
                    entries.push((r, c, Z::new(g, 0.)));
                }
            }
        }
        Ok((iq, entries))
    }

    fn stamps(
        &mut self,
        backend: &dyn ComputeBackend,
        x: &[f64],
        time: f64,
    ) -> SimResult<(Vec<f64>, Vec<Entry>)> {
        let s = &mut self.topo.soa;
        s.transient_time = time;
        s.ext.restore_committed_state();
        s.ext.sync_limiter(x);
        for i in 0..s.diode_names.len() {
            s.diode_vd[i] =
                Soa::node_voltage(x, s.diode_anode[i]) - Soa::node_voltage(x, s.diode_cathode[i]);
        }
        backend.evaluate_devices(s, x)?;
        let mut q = vec![0.; x.len()];
        let mut entries = Vec::new();
        charges(s, x, &mut q, &mut entries);
        for d in &mut self.osdi {
            d.harmonic_stamp(
                x,
                time,
                &mut s.cond_buf,
                &mut s.rhs_buf,
                &mut q,
                |r, c, v| {
                    if v != 0. {
                        entries.push((r, c, Z::new(0., v)))
                    }
                },
            )?;
        }
        Ok((q, entries))
    }
}

pub(super) struct LocalDerivative {
    pub iq: Vec<Vec<Z>>,
    pub lines: Vec<LineTangent>,
}

/// Differentiate device buffers *before* KCL reduction. This avoids
/// subtracting nodal currents dominated by unrelated bias supplies.
pub(super) fn local_derivative(
    sim: &Simulator,
    data: &Spectrum,
    g: &Grid,
    p: &Param,
) -> SimResult<LocalDerivative> {
    // A wider, fourth-order symmetric stencil on OSDI wrapper laws
    // reduces cancellation in weak third-order mixing products.
    if matches!(p.kind, Kind::Osdi(_) | Kind::Wrapper(_)) && p.value != 0. {
        let step = p.value.abs() * 1e-3;
        let mut fine = device_difference(sim, data, g, p, step)?;
        let coarse = device_difference(sim, data, g, p, 2. * step)?;
        for (f, c) in fine
            .iq
            .iter_mut()
            .flatten()
            .zip(coarse.iq.into_iter().flatten())
        {
            *f += (*f - c) / 3.;
        }
        for (f, c) in fine.lines.iter_mut().zip(coarse.lines) {
            f.dz += (f.dz - c.dz) / 3.;
            f.dt += (f.dt - c.dt) / 3.;
        }
        Ok(fine)
    } else {
        device_difference(sim, data, g, p, p.step())
    }
}
fn wrapper_matches_osdi_name(osdi_name: &str, wrapper_inst_name: &str) -> bool {
    let name = osdi_name.to_ascii_lowercase();
    let suffix = format!("_{}", wrapper_inst_name.to_ascii_lowercase());
    name.ends_with(&suffix)
        || name.contains(&format!("{suffix}."))
        || name.contains(&format!("{suffix}#"))
}

fn device_difference(
    sim: &Simulator,
    data: &Spectrum,
    g: &Grid,
    p: &Param,
    h: f64,
) -> SimResult<LocalDerivative> {
    let setup = |step| -> SimResult<_> {
        let mut trial = p.trial(&sim.netlist, &sim.topology.soa, step)?;
        trial.soa.ext.osdi.retain(|d| match p.kind {
            Kind::Osdi(i) => d.name == sim.netlist.osdi_devices[i].name,
            Kind::Wrapper(i) => {
                wrapper_matches_osdi_name(&d.name, &sim.netlist.instance_pins[i].name)
            }
            _ => false,
        });
        Ok(Evaluator::new(trial))
    };
    let (mut plus, mut minus) = (setup(h)?, setup(-h)?);
    let mut result = Vec::with_capacity(g.count);
    let (a, b) = (&plus.topo.soa, &minus.topo.soa);
    if a.cond_buf.len() != b.cond_buf.len()
        || a.rhs_buf.len() != b.rhs_buf.len()
        || a.cap_names != b.cap_names
        || plus.topo.jacobian.row_idx != minus.topo.jacobian.row_idx
    {
        return Err(bad(format!("{} changes device stamp pattern", p.name)));
    }
    let mut conductance = vec![0.; a.cond_buf.len()];
    let mut current = vec![0.; a.rhs_buf.len()];
    for (t, x) in data.samples[..g.count].iter().enumerate() {
        let time = (t % g.n1) as f64 / (g.n1 as f64 * data.tones_hz[0]);
        let (qa, _) = plus.stamps(sim.backend.as_ref(), x, time)?;
        let (qb, _) = minus.stamps(sim.backend.as_ref(), x, time)?;
        let (a, b) = (&plus.topo.soa, &minus.topo.soa);
        let diff = |out: &mut [f64], u: &[f64], v: &[f64]| {
            for ((d, a), b) in out.iter_mut().zip(u).zip(v) {
                *d = (a - b) / (2. * h);
            }
        };
        diff(&mut conductance, &a.cond_buf, &b.cond_buf);
        diff(&mut current, &a.rhs_buf, &b.rhs_buf);
        let jac = &mut plus.topo.jacobian;
        let mut rhs = vec![0.; g.n];
        a.gather_table
            .gather_into(&conductance, &current, &mut jac.values, &mut rhs);
        let mut dr = vec![0.; g.n];
        jac.spmv(x, &mut dr);
        let mut iq = (0..g.n)
            .map(|r| Z::new(dr[r] - rhs[r], (qa[r] - qb[r]) / (2. * h)))
            .collect::<Vec<_>>();
        // Geometry may also drive explicit C/L parasitics in a wrapper.
        for i in 0..a.cap_names.len() {
            let (r, c) = (a.cap_n_pos[i], a.cap_n_neg[i]);
            let dq = (a.cap_capacitance[i] - b.cap_capacitance[i]) / (2. * h)
                * (Soa::node_voltage(x, r) - Soa::node_voltage(x, c));
            if r > 0 {
                iq[r - 1].im += dq;
            }
            if c > 0 {
                iq[c - 1].im -= dq;
            }
        }
        for (i, &br) in a.ind_branch_idx.iter().enumerate() {
            iq[br].im -= (a.ind_inductance[i] - b.ind_inductance[i]) / (2. * h) * x[br];
        }
        for (u, v) in a.ext.mutual.iter().zip(&b.ext.mutual) {
            let (r, c) = (a.ind_branch_idx[u.ind_a], a.ind_branch_idx[u.ind_b]);
            iq[r].im -= (u.m - v.m) / (2. * h) * x[c];
            iq[c].im -= (u.m - v.m) / (2. * h) * x[r];
        }
        result.push(iq);
    }
    let lines = if matches!(p.kind, Kind::Wrapper(_)) {
        LineTangent::between(&plus.topo.soa, &minus.topo.soa, h)
    } else {
        vec![]
    };
    Ok(LocalDerivative { iq: result, lines })
}

#[cfg(test)]
mod tests {
    use super::wrapper_matches_osdi_name;

    #[test]
    fn wrapper_filter_keeps_parallel_m_copies_and_rejects_siblings() {
        assert!(wrapper_matches_osdi_name("Qnpn13G2_Xq1", "Xq1"));
        assert!(wrapper_matches_osdi_name("Qnpn13G2_Xq1#2", "Xq1"));
        assert!(wrapper_matches_osdi_name("Qnpn13G2_Xq1#8", "xq1"));
        assert!(wrapper_matches_osdi_name("Qnpn13G2_Xq1.inner", "Xq1"));
        assert!(wrapper_matches_osdi_name("Qnpn13G2_Xq1#3.inner", "Xq1"));
        assert!(!wrapper_matches_osdi_name("Qnpn13G2_Xq10", "Xq1"));
        assert!(!wrapper_matches_osdi_name("Qnpn13G2_Xq1_2", "Xq1"));
        assert!(!wrapper_matches_osdi_name("Qnpn13G2v_Xq2", "Xq1"));
    }
}
