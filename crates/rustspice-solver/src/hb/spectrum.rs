// SPDX-License-Identifier: Apache-2.0
//! Common HB and shooting outputs. Waves are RMS power waves (sqrt(W)).
#![deny(unsafe_code)]
use super::*;
type Pair = [f64; 2];
fn pair(v: Z) -> Pair {
    [v.re, v.im]
}
pub fn dbm(w: f64) -> Option<f64> {
    (w > 0. && w.is_finite()).then(|| 10. * (1000. * w).log10())
}

#[derive(Clone, Debug, Serialize, Default)]
pub struct Summary {
    pub pdc_w: Option<f64>,
    pub pout_dbm: Option<f64>,
    pub pin_dbm: Option<f64>,
    pub pin_delivered_dbm: Option<f64>,
    pub gain_db: Option<f64>,
    pub gt_db: Option<f64>,
    pub gp_db: Option<f64>,
    pub de_pct: Option<f64>,
    pub pae_pct: Option<f64>,
    pub imd3_dbc: Option<f64>,
    pub iip3_dbm: Option<f64>,
    pub oip3_dbm: Option<f64>,
    pub max_dt_k: Option<f64>,
    pub am_pm_deg: Option<f64>,
}

#[derive(Clone, Debug, Serialize, Default)]
pub struct PortResult {
    pub portnum: usize,
    pub z0_ohm: Pair,
    pub a: Vec<Pair>,
    pub b: Vec<Pair>,
    pub pav_w: f64,
    pub pin_w: f64,
    pub pout_w: f64,
    pub harmonics_dbm: Vec<Option<f64>>,
    #[serde(skip)]
    pub driven: bool,
    #[serde(skip)]
    pub powers: Vec<f64>,
    #[serde(skip)]
    pub voltage: Vec<Z>,
}
#[derive(Clone, Debug, Serialize)]
pub struct Spectrum {
    pub schema: &'static str,
    pub tones_hz: Vec<f64>,
    pub harmonics: Vec<Harmonic>,
    pub converged: bool,
    pub iterations: usize,
    pub residual_norm: f64,
    pub solver_mode: &'static str,
    pub node_phasors: BTreeMap<String, Vec<Pair>>,
    pub branch_phasors: BTreeMap<String, Vec<Pair>>,
    pub ports: Vec<PortResult>,
    pub summary: Summary,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adjoint: Option<adjoint::Adjoint>,
    pub soa_violations: Vec<rustspice_core::watchdog::Violation>,
    #[serde(skip)]
    pub solution: Vec<f64>,
    #[serde(skip)]
    pub samples: Vec<Vec<f64>>,
    #[serde(skip)]
    pub times: Vec<f64>,
}
impl Spectrum {
    pub(super) fn new(
        sim: &Simulator,
        g: &Grid,
        tones: Vec<f64>,
        x: Vec<f64>,
        schema: &'static str,
        mode: &'static str,
    ) -> Self {
        let s = &sim.topology.soa;
        let signal = |r| {
            g.harmonics
                .iter()
                .map(|h| pair(g.read(&x, h, r)))
                .collect::<Vec<_>>()
        };
        let mut node_phasors = BTreeMap::new();
        for (i, name) in s.node_names.iter().enumerate().skip(1) {
            node_phasors.insert(name.clone(), signal(i - 1));
        }
        let mut branch_phasors = BTreeMap::new();
        for (name, &br) in s
            .vsrc_names
            .iter()
            .zip(&s.vsrc_branch_idx)
            .chain(s.ind_names.iter().zip(&s.ind_branch_idx))
            .chain(s.ctl_names.iter().zip(&s.ctl_branch_idx))
        {
            branch_phasors.insert(name.clone(), signal(br));
        }
        let mut dc = 0.;
        let mut ports = Vec::new();
        let mut available = 0.;
        let mut delivered = 0.;
        let mut output = vec![0.; g.harmonics.len()];
        let fundamentals = g
            .harmonics
            .iter()
            .filter(|h| h.orders.iter().map(|i| i.abs()).sum::<i32>() == 1)
            .map(|h| h.index)
            .collect::<Vec<_>>();
        for (i, src) in sim.netlist.v_sources.iter().enumerate() {
            let br = s.vsrc_branch_idx[i];
            dc -= src.waveform.dc_value() * x[br];
            let Some(portnum) = src.portnum else { continue };
            // A fundamental source pull re-normalizes the generator to
            // maintain its available power. Its bias resistance and the
            // reference used to specify higher harmonics stay unchanged.
            let rf = &sim.netlist.rf;
            let z = rf
                .pull
                .as_ref()
                .filter(|p| p.port == portnum && p.source && p.harmonic == 1 && rf.hb.is_some())
                .and_then(|_| rf.ports.get(&src.name)?.gamma.get(&1))
                .map_or(src.z0, |&gamma| impedance(src.z0, gamma));
            let mut p = PortResult {
                portnum,
                z0_ohm: pair(z),
                driven: !matches!(src.waveform, SourceWaveform::Dc(_)),
                ..Default::default()
            };
            for h in &g.harmonics {
                let k = h.index;
                let voltage = |node: usize| {
                    if node == 0 {
                        Z::ZERO
                    } else {
                        g.read(&x, h, node - 1)
                    }
                };
                let v = voltage(src.n_pos) - voltage(src.n_neg);
                let current = -g.read(&x, h, br);
                let scale = if k == 0 { 1. } else { 0.5 };
                let a = (v + z * current) * (scale / z.re).sqrt() / 2.;
                let b = (v - z.conj() * current) * (scale / z.re).sqrt() / 2.;
                let w = scale * (v * current.conj()).re;
                p.voltage.push(v);
                p.a.push(pair(a));
                p.b.push(pair(b));
                p.powers.push(w);
                p.harmonics_dbm.push(dbm(w.abs()));
                if !p.driven {
                    output[k] -= w;
                }
                if fundamentals.contains(&k) {
                    if p.driven {
                        let pav = if let SourceWaveform::Rf { tones, .. } = &src.waveform {
                            tones
                                .iter()
                                .filter(|t| (t.freq - h.freq_hz).abs() < 1e-10 * t.freq)
                                .map(|t| t.peak * t.peak / (8. * z.re))
                                .sum()
                        } else {
                            a.norm_sqr()
                        };
                        p.pav_w += pav;
                        available += pav;
                        delivered += w;
                    }
                    p.pin_w += w.max(0.);
                    p.pout_w += (-w).max(0.);
                }
            }
            ports.push(p);
        }
        for (i, w) in s.isrc_waveforms.iter().enumerate() {
            let v = |id: usize| if id == 0 { 0. } else { x[id - 1] };
            dc -= w.dc_value() * (v(s.isrc_n_pos[i]) - v(s.isrc_n_neg[i]));
        }
        ports.sort_by_key(|p| p.portnum);
        let pout = fundamentals.iter().map(|&k| output[k]).sum::<f64>();
        let gt = dbm(pout).zip(dbm(available)).map(|(a, b)| a - b);
        let mut summary = Summary {
            pdc_w: (dc > 0.).then_some(dc),
            pout_dbm: dbm(pout),
            pin_dbm: dbm(available),
            pin_delivered_dbm: dbm(delivered),
            gain_db: gt,
            gt_db: gt,
            gp_db: dbm(pout).zip(dbm(delivered)).map(|(a, b)| a - b),
            ..Default::default()
        };
        if dc > 0. && pout > 0. {
            summary.de_pct = Some(100. * pout / dc);
            if available > 0. {
                summary.pae_pct = Some(100. * (pout - delivered) / dc);
            }
        }
        let first = fundamentals[0];
        if let (Some(input), Some(load)) = (
            ports.iter().find(|p| p.driven),
            ports.iter().find(|p| !p.driven),
        ) {
            let [r, i] = input.a[first];
            if load.voltage[first].norm() > 0. && r.hypot(i) > 0. {
                summary.am_pm_deg = Some((load.voltage[first] / Z::new(r, i)).arg().to_degrees());
            }
        }
        if tones.len() == 2 {
            let products = g
                .harmonics
                .iter()
                .filter(|h| matches!(h.orders.as_slice(), [2, -1] | [-1, 2] | [-2, 1] | [1, -2]))
                .map(|h| output[h.index])
                .collect::<Vec<_>>();
            if products.len() == 2 {
                let im = products.iter().sum::<f64>() * 0.5;
                if let (Some(fund), Some(im)) = (dbm(pout * 0.5), dbm(im)) {
                    summary.imd3_dbc = Some(im - fund);
                    summary.oip3_dbm = Some(fund + 0.5 * (fund - im));
                    summary.iip3_dbm = dbm(available * 0.5).map(|pin| pin + 0.5 * (fund - im));
                }
            }
        }
        let mut samples = g.samples(&x);
        if tones.len() == 1 {
            samples.push(samples[0].clone());
        }
        let times = (0..samples.len())
            .map(|i| i as f64 / (g.n1 as f64 * tones[0]))
            .collect();
        summary.max_dt_k = rustspice_core::watchdog::max_dt(s, &samples);
        Self {
            schema,
            tones_hz: tones,
            harmonics: g.harmonics.clone(),
            converged: true,
            iterations: 0,
            residual_norm: 0.,
            solver_mode: mode,
            node_phasors,
            branch_phasors,
            ports,
            summary,
            adjoint: None,
            soa_violations: Vec::new(),
            solution: x,
            samples,
            times,
        }
    }
}
