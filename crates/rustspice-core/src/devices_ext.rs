//! Extended SPICE devices evaluated in `f64` on the host:
//! - Bipolar Junction Transistors (`Q`: SPICE3 Gummel-Poon NPN/PNP)
//! - Junction FETs (`J`: Shichman-Hodges NJF/PJF)
//! - MESFETs (`Z`: Statz NMF/PMF)
//! - Voltage- & Current-Controlled Switches (`S`/`SW`, `W`/`CSW`, hard hysteresis & smooth log-cubic)
//! - Behavioral Voltage & Current Sources (`B`: arbitrary nonlinear expressions with exact forward-mode AD)
//! - Lossless Transmission Lines (`T`: Bergeron method of characteristics)
//! - Lossy Transmission Lines (`O`/`LTRA`: Roychowdhury-Pederson Bessel $I_0/I_1$ impulse convolution)

use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};

use crate::error::{SimError, SimResult};
use crate::expr::scale_suffix;
use crate::ext::{
    critical_voltage, depletion_charge, diode_exp, pnjlim, ChargeState, DIODE_EXP_ARG_MAX,
};
use crate::soa::DeviceSoaBuffer;

// =========================================================================================================
// 1. BJT (SPICE3 Gummel-Poon NPN / PNP)
// =========================================================================================================

/// Compiled SPICE3 Gummel-Poon BJT (intrinsic device after series resistances `RB`, `RC`, `RE` are split out).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BjtDevice {
    pub name: String,
    pub collector: usize,
    pub base: usize,
    pub emitter: usize,
    /// `+1.0` for NPN, `-1.0` for PNP.
    pub polarity: f64,
    pub is: f64,
    pub bf: f64,
    pub br: f64,
    pub nf: f64,
    pub nr: f64,
    /// `1 / VAF` (`0.0` when `VAF` is infinite).
    pub inv_vaf: f64,
    /// `1 / VAR` (`0.0` when `VAR` is infinite).
    pub inv_var: f64,
    /// `1 / IKF` (`0.0` when `IKF` is infinite).
    pub inv_ikf: f64,
    /// `1 / IKR` (`0.0` when `IKR` is infinite).
    pub inv_ikr: f64,
    pub ise: f64,
    pub ne: f64,
    pub isc: f64,
    pub nc: f64,
    pub cje: f64,
    pub vje: f64,
    pub mje: f64,
    pub cjc: f64,
    pub vjc: f64,
    pub mjc: f64,
    pub fc: f64,
    pub tf: f64,
    pub tr: f64,
    /// `nf * Vt`, `nr * Vt`, and `pnjlim` critical voltages (set by compiler).
    pub nf_vt: f64,
    pub nr_vt: f64,
    pub vcrit_be: f64,
    pub vcrit_bc: f64,
    /// Last evaluated polarized junction voltages `(vbe, vbc)` for `pnjlim`.
    pub vbe: f64,
    pub vbc: f64,
    pub q_be: ChargeState,
    pub q_bc: ChargeState,
    /// 4 conductance slots: `g_be` (b-e), `g_bc` (b-c), `g_mf` (c-e ctrl b-e), `g_mr` (c-e ctrl b-c).
    pub g_be_idx: u32,
    pub g_bc_idx: u32,
    pub g_mf_idx: u32,
    pub g_mr_idx: u32,
    /// 3 Norton RHS slots: `i_be_eq` (b->e), `i_bc_eq` (b->c), `i_ct_eq` (c->e).
    pub i_be_idx: u32,
    pub i_bc_idx: u32,
    pub i_ct_idx: u32,
}

impl BjtDevice {
    #[inline]
    pub fn stores_charge(&self) -> bool {
        self.cje > 0.0 || self.cjc > 0.0 || self.tf > 0.0 || self.tr > 0.0
    }

    pub fn prepare(&mut self, vt: f64) {
        self.nf_vt = self.nf * vt;
        self.nr_vt = self.nr * vt;
        self.vcrit_be = critical_voltage(self.nf_vt, self.is.max(1e-30));
        self.vcrit_bc = critical_voltage(self.nr_vt, self.is.max(1e-30));
    }

    #[inline]
    pub fn raw_voltages(&self, x: &[f64]) -> (f64, f64) {
        let vc = DeviceSoaBuffer::node_voltage(x, self.collector);
        let vb = DeviceSoaBuffer::node_voltage(x, self.base);
        let ve = DeviceSoaBuffer::node_voltage(x, self.emitter);
        (self.polarity * (vb - ve), self.polarity * (vb - vc))
    }

    #[inline]
    fn eval_dc(
        &self,
        vbe: f64,
        vbc: f64,
        vt: f64,
    ) -> (f64, f64, f64, f64, f64, f64, f64, f64, f64) {
        let (ifwd, gif) = {
            let arg = vbe / self.nf_vt;
            if arg < -40.0 {
                (-self.is, 0.0)
            } else {
                let (e, de, _) = diode_exp(arg);
                (self.is * (e - 1.0), self.is * de / self.nf_vt)
            }
        };
        let (irev, gir) = {
            let arg = vbc / self.nr_vt;
            if arg < -40.0 {
                (-self.is, 0.0)
            } else {
                let (e, de, _) = diode_exp(arg);
                (self.is * (e - 1.0), self.is * de / self.nr_vt)
            }
        };

        // Gummel-Poon base charge factor qb = q1/2 * (1 + sqrt(1 + 4*q2))
        let q1_inv = (1.0 - vbc * self.inv_vaf - vbe * self.inv_var).max(1e-6);
        let q1 = 1.0 / q1_inv;
        let dq1_dvbe = q1 * q1 * self.inv_var;
        let dq1_dvbc = q1 * q1 * self.inv_vaf;

        let (qb, dqb_dvbe, dqb_dvbc) = if self.inv_ikf == 0.0 && self.inv_ikr == 0.0 {
            (q1, dq1_dvbe, dq1_dvbc)
        } else {
            let q2 = ifwd * self.inv_ikf + irev * self.inv_ikr;
            let dq2_dvbe = gif * self.inv_ikf;
            let dq2_dvbc = gir * self.inv_ikr;
            let arg = (1.0 + 4.0 * q2).max(1e-12);
            let sq = arg.sqrt();
            let half_factor = 0.5 * (1.0 + sq);
            let qb = q1 * half_factor;
            let df_dq2 = 1.0 / sq;
            let dqb_dvbe = dq1_dvbe * half_factor + q1 * df_dq2 * dq2_dvbe;
            let dqb_dvbc = dq1_dvbc * half_factor + q1 * df_dq2 * dq2_dvbc;
            (qb, dqb_dvbe, dqb_dvbc)
        };

        let inv_qb = 1.0 / qb;
        let inv_qb2 = inv_qb * inv_qb;
        let diff = ifwd - irev;
        let ict = diff * inv_qb;
        let gmf = (gif * qb - diff * dqb_dvbe) * inv_qb2;
        let gmr = (-gir * qb - diff * dqb_dvbc) * inv_qb2;

        // Base-emitter diode current (ideal + non-ideal recombination)
        let mut ibe = ifwd / self.bf;
        let mut gbe = gif / self.bf;
        if self.ise > 0.0 {
            let ne_vt = self.ne * vt;
            let arg = vbe / ne_vt;
            if arg < -40.0 {
                ibe -= self.ise;
            } else {
                let (e, de, _) = diode_exp(arg);
                ibe += self.ise * (e - 1.0);
                gbe += self.ise * de / ne_vt;
            }
        }

        // Base-collector diode current (ideal + non-ideal recombination)
        let mut ibc = irev / self.br;
        let mut gbc = gir / self.br;
        if self.isc > 0.0 {
            let nc_vt = self.nc * vt;
            let arg = vbc / nc_vt;
            if arg < -40.0 {
                ibc -= self.isc;
            } else {
                let (e, de, _) = diode_exp(arg);
                ibc += self.isc * (e - 1.0);
                gbc += self.isc * de / nc_vt;
            }
        }

        (ibe, gbe, ibc, gbc, ict, gmf, gmr, ifwd * inv_qb, irev)
    }

    /// Returns polarized DC operating-point collector and base currents `(ic, ib)` for noise analysis.
    pub fn dc_currents(&self, x: &[f64], vt: f64) -> (f64, f64) {
        let (vbe, vbc) = self.raw_voltages(x);
        let (ibe, _, ibc, _, ict, _, _, _, _) = self.eval_dc(vbe, vbc, vt);
        (ict - ibc, ibe + ibc)
    }

    pub fn charges_at(&self, vbe: f64, vbc: f64, vt: f64) -> ((f64, f64), (f64, f64)) {
        let (mut qbe, mut cbe) = depletion_charge(vbe, self.cje, self.vje, self.mje, self.fc);
        let (mut qbc, mut cbc) = depletion_charge(vbc, self.cjc, self.vjc, self.mjc, self.fc);
        if self.tf > 0.0 || self.tr > 0.0 {
            let (_, _, _, _, _, gmf, _, if_qb, irev) = self.eval_dc(vbe, vbc, vt);
            if self.tf > 0.0 {
                qbe += self.tf * if_qb;
                cbe += self.tf * gmf.max(0.0);
            }
            if self.tr > 0.0 {
                let arg = vbc / self.nr_vt;
                let gir = if arg < -40.0 {
                    0.0
                } else {
                    let (_, de, _) = diode_exp(arg);
                    self.is * de / self.nr_vt
                };
                qbc += self.tr * irev;
                cbc += self.tr * gir;
            }
        }
        ((qbe, cbe), (qbc, cbc))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn evaluate(
        &mut self,
        voltages: &[f64],
        vt: f64,
        gmin: f64,
        transient: bool,
        a0: f64,
        cond: &mut [f64],
        rhs: &mut [f64],
    ) -> bool {
        let (raw_be, raw_bc) = self.raw_voltages(voltages);
        let vbe = pnjlim(raw_be, self.vbe, self.nf_vt, self.vcrit_be);
        let vbc = pnjlim(raw_bc, self.vbc, self.nr_vt, self.vcrit_bc);
        let limited = (vbe != raw_be
            && ((vbe - raw_be).abs() > 1e-14 || vbe / self.nf_vt > DIODE_EXP_ARG_MAX))
            || (vbc != raw_bc
                && ((vbc - raw_bc).abs() > 1e-14 || vbc / self.nr_vt > DIODE_EXP_ARG_MAX));
        self.vbe = vbe;
        self.vbc = vbc;

        let (mut ibe, mut gbe, mut ibc, mut gbc, ict, gmf, gmr, _, _) = self.eval_dc(vbe, vbc, vt);
        ibe += gmin * vbe;
        gbe += gmin;
        ibc += gmin * vbc;
        gbc += gmin;

        if transient && self.stores_charge() {
            let ((qbe, cbe), (qbc, cbc)) = self.charges_at(vbe, vbc, vt);
            ibe += a0 * qbe + self.q_be.hist;
            gbe += a0 * cbe;
            ibc += a0 * qbc + self.q_bc.hist;
            gbc += a0 * cbc;
        }

        let p = self.polarity;
        cond[self.g_be_idx as usize] = gbe;
        cond[self.g_bc_idx as usize] = gbc;
        cond[self.g_mf_idx as usize] = gmf;
        cond[self.g_mr_idx as usize] = gmr;

        rhs[self.i_be_idx as usize] = p * (ibe - gbe * vbe);
        rhs[self.i_bc_idx as usize] = p * (ibc - gbc * vbc);
        rhs[self.i_ct_idx as usize] = p * (ict - gmf * vbe - gmr * vbc);
        limited
    }
}

// =========================================================================================================
// 2. JFET (SPICE3 Shichman-Hodges NJF / PJF) & MESFET (SPICE3 Statz NMF / PMF)
// =========================================================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum FetKind {
    #[default]
    Jfet,
    MesfetStatz,
}

/// Compiled JFET (`J`) or Statz MESFET (`Z`) intrinsic device.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FetDevice {
    pub name: String,
    pub kind: FetKind,
    pub drain: usize,
    pub gate: usize,
    pub source: usize,
    /// `+1.0` for N-channel (NJF/NMF), `-1.0` for P-channel (PJF/PMF).
    pub polarity: f64,
    pub vto: f64,
    pub beta: f64,
    pub lambda: f64,
    /// Statz doping tail parameter `B` (MESFET only; default 0.3).
    pub b_statz: f64,
    /// Statz saturation voltage parameter `ALPHA` (MESFET only; default 2.0).
    pub alpha: f64,
    pub is: f64,
    pub cgs: f64,
    pub cgd: f64,
    pub pb: f64,
    pub fc: f64,
    pub vcrit: f64,
    pub vgs: f64,
    pub vgd: f64,
    pub q_gs: ChargeState,
    pub q_gd: ChargeState,
    /// Conductance slots: `g_gs`, `g_gd`, `g_ds`, `g_m` (fwd), `g_m_rev` (rev).
    pub g_gs_idx: u32,
    pub g_gd_idx: u32,
    pub g_ds_idx: u32,
    pub g_m_idx: u32,
    pub g_m_rev_idx: u32,
    /// RHS slots: `i_gs_eq` (g->s), `i_gd_eq` (g->d), `i_ds_eq` (d->s).
    pub i_gs_idx: u32,
    pub i_gd_idx: u32,
    pub i_ds_idx: u32,
}

impl FetDevice {
    #[inline]
    pub fn stores_charge(&self) -> bool {
        self.cgs > 0.0 || self.cgd > 0.0
    }

    pub fn prepare(&mut self, vt: f64) {
        self.vcrit = critical_voltage(vt, self.is.max(1e-30));
    }

    #[inline]
    pub fn raw_voltages(&self, x: &[f64]) -> (f64, f64) {
        let vd = DeviceSoaBuffer::node_voltage(x, self.drain);
        let vg = DeviceSoaBuffer::node_voltage(x, self.gate);
        let vs = DeviceSoaBuffer::node_voltage(x, self.source);
        (self.polarity * (vg - vs), self.polarity * (vg - vd))
    }

    #[inline]
    fn channel_forward(&self, vgs: f64, vds: f64) -> (f64, f64, f64) {
        let vgst = vgs - self.vto;
        if vgst <= 0.0 {
            return (0.0, 0.0, 0.0);
        }
        let clm = 1.0 + self.lambda * vds;
        match self.kind {
            FetKind::Jfet => {
                if vds >= vgst {
                    // Saturation: beta * vgst^2 * (1 + lambda * vds)
                    let base = self.beta * vgst * vgst;
                    let ids = base * clm;
                    let gm = 2.0 * self.beta * vgst * clm;
                    let gds = base * self.lambda;
                    (ids, gm, gds)
                } else {
                    // Linear: beta * vds * (2*vgst - vds) * (1 + lambda * vds)
                    let poly = vds * (2.0 * vgst - vds);
                    let ids = self.beta * poly * clm;
                    let gm = 2.0 * self.beta * vds * clm;
                    let gds = self.beta * ((2.0 * vgst - 2.0 * vds) * clm + poly * self.lambda);
                    (ids, gm, gds)
                }
            }
            FetKind::MesfetStatz => {
                // Statz (1987) SPICE3f5:
                // Id = (beta * vgst^2 / (1 + b * vgst)) * fv(vds) * (1 + lambda * vds)
                // where fv(vds) = 1 - (1 - alpha*vds/3)^3 for alpha*vds < 3, else 1.
                let den = 1.0 + self.b_statz * vgst;
                let base = self.beta * vgst * vgst / den;
                let dbase_dvgs = self.beta * vgst * (2.0 + self.b_statz * vgst) / (den * den);
                let av = self.alpha * vds;
                let (fv, dfv_dvds) = if av < 3.0 {
                    let u = 1.0 - av / 3.0;
                    (1.0 - u * u * u, self.alpha * u * u)
                } else {
                    (1.0, 0.0)
                };
                let ids = base * fv * clm;
                let gm = dbase_dvgs * fv * clm;
                let gds = base * (dfv_dvds * clm + fv * self.lambda);
                (ids, gm, gds)
            }
        }
    }

    pub fn charges_at(&self, vgs: f64, vgd: f64) -> ((f64, f64), (f64, f64)) {
        (
            depletion_charge(vgs, self.cgs, self.pb, 0.5, self.fc),
            depletion_charge(vgd, self.cgd, self.pb, 0.5, self.fc),
        )
    }

    /// Returns small-signal `(gm, igs, igd)` at DC operating point `x` for `.noise` analysis.
    pub fn dc_noise_params(&self, x: &[f64], vt: f64) -> (f64, f64, f64) {
        let (vgs, vgd) = self.raw_voltages(x);
        let vds = vgs - vgd;
        let (_, gm, _) = if vds >= 0.0 {
            self.channel_forward(vgs, vds)
        } else {
            self.channel_forward(vgd, -vds)
        };
        let gate_i = |vj: f64| -> f64 {
            let arg = vj / vt;
            if arg < -40.0 {
                -self.is
            } else {
                let (e, _, _) = diode_exp(arg);
                self.is * (e - 1.0)
            }
        };
        (gm, gate_i(vgs), gate_i(vgd))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn evaluate(
        &mut self,
        voltages: &[f64],
        vt: f64,
        gmin: f64,
        transient: bool,
        a0: f64,
        cond: &mut [f64],
        rhs: &mut [f64],
    ) -> bool {
        let (raw_gs, raw_gd) = self.raw_voltages(voltages);
        let vgs = pnjlim(raw_gs, self.vgs, vt, self.vcrit);
        let vgd = pnjlim(raw_gd, self.vgd, vt, self.vcrit);
        let limited = (vgs != raw_gs
            && ((vgs - raw_gs).abs() > 1e-14 || vgs / vt > DIODE_EXP_ARG_MAX))
            || (vgd != raw_gd && ((vgd - raw_gd).abs() > 1e-14 || vgd / vt > DIODE_EXP_ARG_MAX));
        self.vgs = vgs;
        self.vgd = vgd;
        let vds = vgs - vgd;

        // Gate junction diodes
        let gate_diode = |vj: f64| -> (f64, f64) {
            let arg = vj / vt;
            if arg < -40.0 {
                (-self.is + gmin * vj, gmin)
            } else {
                let (e, de, _) = diode_exp(arg);
                (self.is * (e - 1.0) + gmin * vj, self.is * de / vt + gmin)
            }
        };
        let (mut igs, mut ggs) = gate_diode(vgs);
        let (mut igd, mut ggd) = gate_diode(vgd);
        if transient && self.stores_charge() {
            let ((qgs, cgs), (qgd, cgd)) = self.charges_at(vgs, vgd);
            igs += a0 * qgs + self.q_gs.hist;
            ggs += a0 * cgs;
            igd += a0 * qgd + self.q_gd.hist;
            ggd += a0 * cgd;
        }

        // Channel current (symmetric under drain-source swap when vds < 0)
        let (ids, gm_fwd, gm_rev, gds) = if vds >= 0.0 {
            let (id, gm, gd) = self.channel_forward(vgs, vds);
            (id + gmin * vds, gm, 0.0, gd + gmin)
        } else {
            let (id, gm, gd) = self.channel_forward(vgd, -vds);
            (-id + gmin * vds, 0.0, -gm, gd + gmin)
        };

        let p = self.polarity;
        cond[self.g_gs_idx as usize] = ggs;
        cond[self.g_gd_idx as usize] = ggd;
        cond[self.g_ds_idx as usize] = gds;
        cond[self.g_m_idx as usize] = gm_fwd;
        cond[self.g_m_rev_idx as usize] = gm_rev;

        rhs[self.i_gs_idx as usize] = p * (igs - ggs * vgs);
        rhs[self.i_gd_idx as usize] = p * (igd - ggd * vgd);
        let ieq_ds = if vds >= 0.0 {
            ids - gds * vds - gm_fwd * vgs
        } else {
            ids - gds * vds - gm_rev * vgd
        };
        rhs[self.i_ds_idx as usize] = p * ieq_ds;
        limited
    }
}

// =========================================================================================================
// 3. Voltage- and Current-Controlled Switches (S / SW and W / CSW)
// =========================================================================================================

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum SwitchControl {
    Voltage { nc_pos: usize, nc_neg: usize },
    Current { branch_idx: usize },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SwitchDevice {
    pub name: String,
    pub n_pos: usize,
    pub n_neg: usize,
    pub control: SwitchControl,
    pub threshold: f64,
    pub hysteresis: f64,
    pub g_on: f64,
    pub g_off: f64,
    pub closed: bool,
    #[serde(default)]
    pub committed_closed: bool,
    pub g_sw_idx: u32,
    pub g_ctrl_idx: u32,
    pub rhs_idx: u32,
}

impl SwitchDevice {
    pub fn snapshot_committed_state(&mut self) {
        self.committed_closed = self.closed;
    }

    pub fn restore_committed_state(&mut self) {
        self.closed = self.committed_closed;
    }

    pub fn evaluate(&mut self, voltages: &[f64], gmin: f64, cond: &mut [f64], rhs: &mut [f64]) {
        let ctrl = match self.control {
            SwitchControl::Voltage { nc_pos, nc_neg } => {
                DeviceSoaBuffer::node_voltage(voltages, nc_pos)
                    - DeviceSoaBuffer::node_voltage(voltages, nc_neg)
            }
            SwitchControl::Current { branch_idx } => voltages[branch_idx],
        };
        let v_sw = DeviceSoaBuffer::node_voltage(voltages, self.n_pos)
            - DeviceSoaBuffer::node_voltage(voltages, self.n_neg);

        if self.hysteresis >= 0.0 {
            if ctrl > self.threshold + self.hysteresis {
                self.closed = true;
            } else if ctrl < self.threshold - self.hysteresis {
                self.closed = false;
            }
            let g = if self.closed { self.g_on } else { self.g_off } + gmin;
            cond[self.g_sw_idx as usize] = g;
            cond[self.g_ctrl_idx as usize] = 0.0;
            rhs[self.rhs_idx as usize] = 0.0;
        } else {
            // Smooth log-cubic transition over [vt - |vh|, vt + |vh|] (PSpice / ngspice convention)
            let h = -self.hysteresis;
            let x = (ctrl - self.threshold) / h;
            let (g, dg) = if x <= -1.0 {
                (self.g_off, 0.0)
            } else if x >= 1.0 {
                (self.g_on, 0.0)
            } else {
                let gm = (self.g_on * self.g_off).sqrt();
                let ln_g = 0.5 * (self.g_on / self.g_off).ln();
                let poly = 1.5 * x - 0.5 * x * x * x;
                let g_val = gm * (ln_g * poly).exp();
                let dg_val = g_val * ln_g * (1.5 - 1.5 * x * x) / h;
                (g_val, dg_val)
            };
            let g_tot = g + gmin;
            let gm_ctrl = dg * v_sw;
            cond[self.g_sw_idx as usize] = g_tot;
            cond[self.g_ctrl_idx as usize] = gm_ctrl;
            rhs[self.rhs_idx as usize] = -gm_ctrl * ctrl;
        }
    }
}

// =========================================================================================================
// 4. Behavioral Sources (`B`: V=<expr> / I=<expr>) with Exact Forward-Mode Automatic Differentiation
// =========================================================================================================

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum BehaviorNode {
    Const(f64),
    Time,
    /// Variable slot `0..deps.len()` pointing into `BehaviorSource::dep_mna_idx`.
    Var(usize),
    Neg(Box<BehaviorNode>),
    Add(Box<BehaviorNode>, Box<BehaviorNode>),
    Sub(Box<BehaviorNode>, Box<BehaviorNode>),
    Mul(Box<BehaviorNode>, Box<BehaviorNode>),
    Div(Box<BehaviorNode>, Box<BehaviorNode>),
    Pow(Box<BehaviorNode>, Box<BehaviorNode>),
    /// Comparison / boolean operators (piecewise-constant derivative = 0).
    Cmp {
        op: CmpOp,
        lhs: Box<BehaviorNode>,
        rhs: Box<BehaviorNode>,
    },
    Ternary {
        cond: Box<BehaviorNode>,
        then_br: Box<BehaviorNode>,
        else_br: Box<BehaviorNode>,
    },
    UnaryFn {
        op: UnaryOp,
        arg: Box<BehaviorNode>,
    },
    BinaryFn {
        op: BinaryOp,
        a: Box<BehaviorNode>,
        b: Box<BehaviorNode>,
    },
    Limit {
        x: Box<BehaviorNode>,
        lo: Box<BehaviorNode>,
        hi: Box<BehaviorNode>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnaryOp {
    Abs,
    Sqrt,
    Exp,
    Ln,
    Log10,
    Sin,
    Cos,
    Tan,
    Asin,
    Acos,
    Atan,
    Sinh,
    Cosh,
    Tanh,
    Sgn,
    Step,
    Uramp,
    Floor,
    Ceil,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BinaryOp {
    Min,
    Max,
    Atan2,
    Hypot,
    Pwr,
    Pwrs,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BehaviorKind {
    Voltage,
    Current,
}

/// Compiled behavioral source `B<name> <n+> <n-> V|I = <expr>`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BehaviorSource {
    pub name: String,
    pub kind: BehaviorKind,
    pub n_pos: usize,
    pub n_neg: usize,
    /// MNA unknown indices (`0..mna_dim`) that the expression depends on.
    pub dep_mna_idx: Vec<usize>,
    /// `cond_buf` slot for each partial derivative `df / d(x[dep_mna_idx[k]])`.
    pub cond_buf_idx: Vec<u32>,
    pub rhs_buf_idx: u32,
    pub expr: BehaviorNode,
}

/// Forward-mode dual value `(val, grad[0..n_deps])` allocated in a tiny stack/Vec.
struct Dual {
    val: f64,
    grad: Vec<f64>,
}

impl Dual {
    #[inline]
    fn constant(val: f64, n: usize) -> Self {
        Self {
            val,
            grad: vec![0.0; n],
        }
    }

    #[inline]
    fn scale_chain(val: f64, d_out_d_arg: f64, arg: &Dual) -> Self {
        Self {
            val,
            grad: arg.grad.iter().map(|&g| d_out_d_arg * g).collect(),
        }
    }
}

impl BehaviorNode {
    fn eval_dual(&self, dep_vals: &[f64], time: f64) -> Dual {
        let n = dep_vals.len();
        match self {
            Self::Const(c) => Dual::constant(*c, n),
            Self::Time => Dual::constant(time, n),
            &Self::Var(k) => {
                let mut grad = vec![0.0; n];
                grad[k] = 1.0;
                Dual {
                    val: dep_vals[k],
                    grad,
                }
            }
            Self::Neg(a) => {
                let da = a.eval_dual(dep_vals, time);
                Dual {
                    val: -da.val,
                    grad: da.grad.into_iter().map(|g| -g).collect(),
                }
            }
            Self::Add(a, b) => {
                let da = a.eval_dual(dep_vals, time);
                let db = b.eval_dual(dep_vals, time);
                Dual {
                    val: da.val + db.val,
                    grad: da
                        .grad
                        .iter()
                        .zip(&db.grad)
                        .map(|(&ga, &gb)| ga + gb)
                        .collect(),
                }
            }
            Self::Sub(a, b) => {
                let da = a.eval_dual(dep_vals, time);
                let db = b.eval_dual(dep_vals, time);
                Dual {
                    val: da.val - db.val,
                    grad: da
                        .grad
                        .iter()
                        .zip(&db.grad)
                        .map(|(&ga, &gb)| ga - gb)
                        .collect(),
                }
            }
            Self::Mul(a, b) => {
                let da = a.eval_dual(dep_vals, time);
                let db = b.eval_dual(dep_vals, time);
                Dual {
                    val: da.val * db.val,
                    grad: da
                        .grad
                        .iter()
                        .zip(&db.grad)
                        .map(|(&ga, &gb)| ga * db.val + da.val * gb)
                        .collect(),
                }
            }
            Self::Div(a, b) => {
                let da = a.eval_dual(dep_vals, time);
                let db = b.eval_dual(dep_vals, time);
                let denom = if db.val.abs() < 1e-300 {
                    db.val.signum() * 1e-300
                } else {
                    db.val
                };
                let inv = 1.0 / denom;
                let inv2 = inv * inv;
                Dual {
                    val: da.val * inv,
                    grad: da
                        .grad
                        .iter()
                        .zip(&db.grad)
                        .map(|(&ga, &gb)| (ga * denom - da.val * gb) * inv2)
                        .collect(),
                }
            }
            Self::Pow(a, b) => {
                let da = a.eval_dual(dep_vals, time);
                let db = b.eval_dual(dep_vals, time);
                let val = da.val.powf(db.val);
                let df_da = if da.val == 0.0 && db.val > 1.0 {
                    0.0
                } else {
                    db.val * da.val.powf(db.val - 1.0)
                };
                let df_db = if da.val > 0.0 { val * da.val.ln() } else { 0.0 };
                Dual {
                    val,
                    grad: da
                        .grad
                        .iter()
                        .zip(&db.grad)
                        .map(|(&ga, &gb)| {
                            let ta = if ga != 0.0 { df_da * ga } else { 0.0 };
                            let tb = if gb != 0.0 { df_db * gb } else { 0.0 };
                            ta + tb
                        })
                        .collect(),
                }
            }
            Self::Cmp { op, lhs, rhs } => {
                let a = lhs.eval_dual(dep_vals, time).val;
                let b = rhs.eval_dual(dep_vals, time).val;
                let res = match op {
                    CmpOp::Eq => a == b,
                    CmpOp::Ne => a != b,
                    CmpOp::Lt => a < b,
                    CmpOp::Le => a <= b,
                    CmpOp::Gt => a > b,
                    CmpOp::Ge => a >= b,
                    CmpOp::And => a != 0.0 && b != 0.0,
                    CmpOp::Or => a != 0.0 || b != 0.0,
                };
                Dual::constant(if res { 1.0 } else { 0.0 }, n)
            }
            Self::Ternary {
                cond,
                then_br,
                else_br,
            } => {
                if cond.eval_dual(dep_vals, time).val != 0.0 {
                    then_br.eval_dual(dep_vals, time)
                } else {
                    else_br.eval_dual(dep_vals, time)
                }
            }
            Self::UnaryFn { op, arg } => {
                let da = arg.eval_dual(dep_vals, time);
                let x = da.val;
                match op {
                    UnaryOp::Abs => {
                        let d = if x > 0.0 {
                            1.0
                        } else if x < 0.0 {
                            -1.0
                        } else {
                            0.0
                        };
                        Dual::scale_chain(x.abs(), d, &da)
                    }
                    UnaryOp::Sqrt => {
                        let s = x.max(0.0).sqrt();
                        let d = if s > 0.0 { 0.5 / s } else { 0.0 };
                        Dual::scale_chain(s, d, &da)
                    }
                    UnaryOp::Exp => {
                        let (e, de, _) = diode_exp(x);
                        Dual::scale_chain(e, de, &da)
                    }
                    UnaryOp::Ln => {
                        let xp = x.max(1e-300);
                        Dual::scale_chain(xp.ln(), 1.0 / xp, &da)
                    }
                    UnaryOp::Log10 => {
                        let xp = x.max(1e-300);
                        Dual::scale_chain(xp.log10(), 1.0 / (xp * std::f64::consts::LN_10), &da)
                    }
                    UnaryOp::Sin => Dual::scale_chain(x.sin(), x.cos(), &da),
                    UnaryOp::Cos => Dual::scale_chain(x.cos(), -x.sin(), &da),
                    UnaryOp::Tan => {
                        let c = x.cos();
                        Dual::scale_chain(x.tan(), 1.0 / (c * c).max(1e-30), &da)
                    }
                    UnaryOp::Asin => {
                        let xc = x.clamp(-1.0 + 1e-15, 1.0 - 1e-15);
                        Dual::scale_chain(xc.asin(), 1.0 / (1.0 - xc * xc).sqrt(), &da)
                    }
                    UnaryOp::Acos => {
                        let xc = x.clamp(-1.0 + 1e-15, 1.0 - 1e-15);
                        Dual::scale_chain(xc.acos(), -1.0 / (1.0 - xc * xc).sqrt(), &da)
                    }
                    UnaryOp::Atan => Dual::scale_chain(x.atan(), 1.0 / (1.0 + x * x), &da),
                    UnaryOp::Sinh => Dual::scale_chain(x.sinh(), x.cosh(), &da),
                    UnaryOp::Cosh => Dual::scale_chain(x.cosh(), x.sinh(), &da),
                    UnaryOp::Tanh => {
                        let th = x.tanh();
                        Dual::scale_chain(th, 1.0 - th * th, &da)
                    }
                    UnaryOp::Sgn => {
                        let s = if x > 0.0 {
                            1.0
                        } else if x < 0.0 {
                            -1.0
                        } else {
                            0.0
                        };
                        Dual::constant(s, n)
                    }
                    UnaryOp::Step => Dual::constant(if x > 0.0 { 1.0 } else { 0.0 }, n),
                    UnaryOp::Uramp => {
                        if x > 0.0 {
                            da
                        } else {
                            Dual::constant(0.0, n)
                        }
                    }
                    UnaryOp::Floor => Dual::constant(x.floor(), n),
                    UnaryOp::Ceil => Dual::constant(x.ceil(), n),
                }
            }
            Self::BinaryFn { op, a, b } => {
                let da = a.eval_dual(dep_vals, time);
                let db = b.eval_dual(dep_vals, time);
                match op {
                    BinaryOp::Min => {
                        if da.val <= db.val {
                            da
                        } else {
                            db
                        }
                    }
                    BinaryOp::Max => {
                        if da.val >= db.val {
                            da
                        } else {
                            db
                        }
                    }
                    BinaryOp::Atan2 => {
                        let r2 = (da.val * da.val + db.val * db.val).max(1e-300);
                        Dual {
                            val: da.val.atan2(db.val),
                            grad: da
                                .grad
                                .iter()
                                .zip(&db.grad)
                                .map(|(&ga, &gb)| (db.val * ga - da.val * gb) / r2)
                                .collect(),
                        }
                    }
                    BinaryOp::Hypot => {
                        let h = da.val.hypot(db.val);
                        let inv = if h > 0.0 { 1.0 / h } else { 0.0 };
                        Dual {
                            val: h,
                            grad: da
                                .grad
                                .iter()
                                .zip(&db.grad)
                                .map(|(&ga, &gb)| (da.val * ga + db.val * gb) * inv)
                                .collect(),
                        }
                    }
                    BinaryOp::Pwr | BinaryOp::Pwrs => {
                        let s = if da.val < 0.0 { -1.0 } else { 1.0 };
                        let mag = da.val.abs();
                        let p = mag.powf(db.val);
                        let val = if *op == BinaryOp::Pwr {
                            p * da.val.signum()
                        } else {
                            p * s
                        };
                        let df_da = if mag > 0.0 {
                            db.val * mag.powf(db.val - 1.0)
                        } else {
                            0.0
                        };
                        let df_db = if mag > 0.0 { val * mag.ln() } else { 0.0 };
                        Dual {
                            val,
                            grad: da
                                .grad
                                .iter()
                                .zip(&db.grad)
                                .map(|(&ga, &gb)| df_da * ga + df_db * gb)
                                .collect(),
                        }
                    }
                }
            }
            Self::Limit { x, lo, hi } => {
                let dx = x.eval_dual(dep_vals, time);
                let dlo = lo.eval_dual(dep_vals, time);
                let dhi = hi.eval_dual(dep_vals, time);
                let (low, high) = if dlo.val <= dhi.val {
                    (dlo, dhi)
                } else {
                    (dhi, dlo)
                };
                if dx.val < low.val {
                    low
                } else if dx.val > high.val {
                    high
                } else {
                    dx
                }
            }
        }
    }
}

impl BehaviorSource {
    pub fn evaluate(&self, voltages: &[f64], time: f64, cond: &mut [f64], rhs: &mut [f64]) {
        let dep_vals: Vec<f64> = self.dep_mna_idx.iter().map(|&idx| voltages[idx]).collect();
        let d = self.expr.eval_dual(&dep_vals, time);
        let mut lin_sum = 0.0;
        for (k, (&c_idx, &g)) in self.cond_buf_idx.iter().zip(d.grad.iter()).enumerate() {
            let g_clean = if g.is_finite() { g } else { 0.0 };
            cond[c_idx as usize] = g_clean;
            lin_sum += g_clean * dep_vals[k];
        }
        rhs[self.rhs_buf_idx as usize] = d.val - lin_sum;
    }
}

/// Compiler for SPICE behavioral expressions (`V = ...` or `I = ...`) resolving `v(node)`,
/// `v(n1, n2)`, `i(vsrc)`, `time`, parameters, and functions into a [`BehaviorNode`] + unique MNA deps.
pub fn compile_behavior_expr(
    src: &str,
    params: &FxHashMap<String, f64>,
    node_lookup: &dyn Fn(&str) -> Option<usize>,
    vsrc_branch_lookup: &dyn Fn(&str) -> Option<usize>,
) -> SimResult<(BehaviorNode, Vec<usize>)> {
    #[derive(Clone, Debug, PartialEq)]
    enum BTok {
        Num(f64),
        Ident(String),
        Op(&'static str),
    }

    let b = src.as_bytes();
    let mut toks = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c.is_ascii_digit() || (c == b'.' && b.get(i + 1).is_some_and(u8::is_ascii_digit)) {
            let mut j = i;
            while j < b.len() && (b[j].is_ascii_digit() || b[j] == b'.') {
                j += 1;
            }
            if j < b.len()
                && (b[j] == b'e' || b[j] == b'E')
                && (b.get(j + 1).is_some_and(u8::is_ascii_digit)
                    || (matches!(b.get(j + 1), Some(b'+' | b'-'))
                        && b.get(j + 2).is_some_and(u8::is_ascii_digit)))
            {
                j += 2;
                while j < b.len() && b[j].is_ascii_digit() {
                    j += 1;
                }
            }
            let base: f64 = src[i..j].parse().map_err(|_| {
                SimError::TopologyError(format!(
                    "invalid number `{}` in behavioral expression `{src}`",
                    &src[i..j]
                ))
            })?;
            let k = j;
            while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
                j += 1;
            }
            toks.push(BTok::Num(base * scale_suffix(&src[k..j])));
            i = j;
            continue;
        }
        if c.is_ascii_alphabetic() || c == b'_' {
            let mut j = i;
            while j < b.len()
                && (b[j].is_ascii_alphanumeric()
                    || matches!(b[j], b'_' | b'.' | b'$' | b'#' | b'/'))
            {
                // Stop before `.` only if not inside identifier? Node names inside subckts use `.` like `x1.a`!
                // Wait: `/` is division operator, never part of identifier!
                if b[j] == b'/' {
                    break;
                }
                j += 1;
            }
            toks.push(BTok::Ident(src[i..j].to_ascii_lowercase()));
            i = j;
            continue;
        }
        let two = src.get(i..i + 2).unwrap_or("");
        let op2: &'static str = match two {
            "**" => "^",
            "==" => "==",
            "!=" => "!=",
            "<=" => "<=",
            ">=" => ">=",
            "&&" => "&&",
            "||" => "||",
            _ => "",
        };
        if !op2.is_empty() {
            toks.push(BTok::Op(op2));
            i += 2;
            continue;
        }
        let op1: &'static str = match c {
            b'+' => "+",
            b'-' => "-",
            b'*' => "*",
            b'/' => "/",
            b'^' => "^",
            b'(' => "(",
            b')' => ")",
            b',' => ",",
            b'?' => "?",
            b':' => ":",
            b'<' => "<",
            b'>' => ">",
            b'!' => "!",
            _ => {
                return Err(SimError::TopologyError(format!(
                    "unexpected character `{}` in behavioral expression `{src}`",
                    c as char
                )))
            }
        };
        toks.push(BTok::Op(op1));
        i += 1;
    }

    struct BParser<'a> {
        toks: &'a [BTok],
        pos: usize,
        params: &'a FxHashMap<String, f64>,
        node_lookup: &'a dyn Fn(&str) -> Option<usize>,
        vsrc_branch_lookup: &'a dyn Fn(&str) -> Option<usize>,
        deps: Vec<usize>,
    }

    impl BParser<'_> {
        fn add_dep(&mut self, mna_idx: usize) -> usize {
            if let Some(k) = self.deps.iter().position(|&d| d == mna_idx) {
                k
            } else {
                self.deps.push(mna_idx);
                self.deps.len() - 1
            }
        }

        fn node_expr(&mut self, raw: &str) -> Result<BehaviorNode, String> {
            let id = (self.node_lookup)(raw)
                .ok_or_else(|| format!("unknown node `{raw}` in behavioral source"))?;
            if id == 0 {
                Ok(BehaviorNode::Const(0.0))
            } else {
                Ok(BehaviorNode::Var(self.add_dep(id - 1)))
            }
        }

        fn peek_op(&self) -> Option<&'static str> {
            match self.toks.get(self.pos) {
                Some(BTok::Op(o)) => Some(o),
                _ => None,
            }
        }

        fn eat(&mut self, op: &str) -> bool {
            if self.peek_op() == Some(op) {
                self.pos += 1;
                true
            } else {
                false
            }
        }

        fn expect(&mut self, op: &str) -> Result<(), String> {
            if self.eat(op) {
                Ok(())
            } else {
                Err(format!("expected `{op}`"))
            }
        }

        fn read_name_token(&mut self) -> Result<String, String> {
            match self.toks.get(self.pos).cloned() {
                Some(BTok::Ident(s)) => {
                    self.pos += 1;
                    Ok(s)
                }
                Some(BTok::Num(v)) => {
                    self.pos += 1;
                    // Handle numeric node names like `v(1)` or `v(0)`!
                    if v.fract() == 0.0 && v >= 0.0 {
                        Ok(format!("{}", v as u64))
                    } else {
                        Ok(format!("{v}"))
                    }
                }
                _ => Err("expected node or source name".to_string()),
            }
        }

        fn ternary(&mut self, depth: usize) -> Result<BehaviorNode, String> {
            if depth > 128 {
                return Err("behavioral expression nested too deeply".to_string());
            }
            let c = self.binary(0, depth + 1)?;
            if self.eat("?") {
                let t = self.ternary(depth + 1)?;
                self.expect(":")?;
                let e = self.ternary(depth + 1)?;
                return Ok(BehaviorNode::Ternary {
                    cond: Box::new(c),
                    then_br: Box::new(t),
                    else_br: Box::new(e),
                });
            }
            Ok(c)
        }

        fn binary(&mut self, level: usize, depth: usize) -> Result<BehaviorNode, String> {
            const LEVELS: [&[&str]; 6] = [
                &["||"],
                &["&&"],
                &["==", "!="],
                &["<", "<=", ">", ">="],
                &["+", "-"],
                &["*", "/"],
            ];
            if level == LEVELS.len() {
                return self.unary(depth + 1);
            }
            let mut lhs = self.binary(level + 1, depth + 1)?;
            while let Some(op) = self.peek_op().filter(|o| LEVELS[level].contains(o)) {
                self.pos += 1;
                let rhs = self.binary(level + 1, depth + 1)?;
                lhs = match op {
                    "+" => BehaviorNode::Add(Box::new(lhs), Box::new(rhs)),
                    "-" => BehaviorNode::Sub(Box::new(lhs), Box::new(rhs)),
                    "*" => BehaviorNode::Mul(Box::new(lhs), Box::new(rhs)),
                    "/" => BehaviorNode::Div(Box::new(lhs), Box::new(rhs)),
                    "==" => BehaviorNode::Cmp {
                        op: CmpOp::Eq,
                        lhs: Box::new(lhs),
                        rhs: Box::new(rhs),
                    },
                    "!=" => BehaviorNode::Cmp {
                        op: CmpOp::Ne,
                        lhs: Box::new(lhs),
                        rhs: Box::new(rhs),
                    },
                    "<" => BehaviorNode::Cmp {
                        op: CmpOp::Lt,
                        lhs: Box::new(lhs),
                        rhs: Box::new(rhs),
                    },
                    "<=" => BehaviorNode::Cmp {
                        op: CmpOp::Le,
                        lhs: Box::new(lhs),
                        rhs: Box::new(rhs),
                    },
                    ">" => BehaviorNode::Cmp {
                        op: CmpOp::Gt,
                        lhs: Box::new(lhs),
                        rhs: Box::new(rhs),
                    },
                    ">=" => BehaviorNode::Cmp {
                        op: CmpOp::Ge,
                        lhs: Box::new(lhs),
                        rhs: Box::new(rhs),
                    },
                    "&&" => BehaviorNode::Cmp {
                        op: CmpOp::And,
                        lhs: Box::new(lhs),
                        rhs: Box::new(rhs),
                    },
                    _ => BehaviorNode::Cmp {
                        op: CmpOp::Or,
                        lhs: Box::new(lhs),
                        rhs: Box::new(rhs),
                    },
                };
            }
            Ok(lhs)
        }

        fn unary(&mut self, depth: usize) -> Result<BehaviorNode, String> {
            if self.eat("-") {
                return Ok(BehaviorNode::Neg(Box::new(self.unary(depth + 1)?)));
            }
            if self.eat("+") {
                return self.unary(depth + 1);
            }
            if self.eat("!") {
                let inner = self.unary(depth + 1)?;
                return Ok(BehaviorNode::Cmp {
                    op: CmpOp::Eq,
                    lhs: Box::new(inner),
                    rhs: Box::new(BehaviorNode::Const(0.0)),
                });
            }
            self.power(depth + 1)
        }

        fn power(&mut self, depth: usize) -> Result<BehaviorNode, String> {
            let base = self.primary(depth + 1)?;
            if self.eat("^") {
                let exp = self.unary(depth + 1)?;
                return Ok(BehaviorNode::Pow(Box::new(base), Box::new(exp)));
            }
            Ok(base)
        }

        fn primary(&mut self, depth: usize) -> Result<BehaviorNode, String> {
            match self.toks.get(self.pos).cloned() {
                Some(BTok::Num(v)) => {
                    self.pos += 1;
                    Ok(BehaviorNode::Const(v))
                }
                Some(BTok::Op("(")) => {
                    self.pos += 1;
                    let v = self.ternary(depth + 1)?;
                    self.expect(")")?;
                    Ok(v)
                }
                Some(BTok::Ident(name)) => {
                    self.pos += 1;
                    if name == "v" && self.eat("(") {
                        let n1 = self.read_name_token()?;
                        let e1 = self.node_expr(&n1)?;
                        if self.eat(",") {
                            let n2 = self.read_name_token()?;
                            let e2 = self.node_expr(&n2)?;
                            self.expect(")")?;
                            return Ok(BehaviorNode::Sub(Box::new(e1), Box::new(e2)));
                        }
                        self.expect(")")?;
                        return Ok(e1);
                    }
                    if name == "i" && self.eat("(") {
                        let src_name = self.read_name_token()?;
                        self.expect(")")?;
                        let br = (self.vsrc_branch_lookup)(&src_name).ok_or_else(|| {
                            format!("unknown voltage source `{src_name}` in `i({src_name})`")
                        })?;
                        return Ok(BehaviorNode::Var(self.add_dep(br)));
                    }
                    if self.eat("(") {
                        let mut args = Vec::new();
                        if !self.eat(")") {
                            loop {
                                args.push(self.ternary(depth + 1)?);
                                if self.eat(")") {
                                    break;
                                }
                                self.expect(",")?;
                            }
                        }
                        return self.call(&name, args);
                    }
                    if name == "time" {
                        return Ok(BehaviorNode::Time);
                    }
                    if let Some(&v) = self.params.get(&name) {
                        return Ok(BehaviorNode::Const(v));
                    }
                    match name.as_str() {
                        "pi" => Ok(BehaviorNode::Const(std::f64::consts::PI)),
                        "e" => Ok(BehaviorNode::Const(std::f64::consts::E)),
                        _ => Err(format!("unknown identifier `{name}` in behavioral source")),
                    }
                }
                Some(BTok::Op(o)) => Err(format!("unexpected `{o}` in behavioral source")),
                None => Err("unexpected end of behavioral expression".to_string()),
            }
        }

        fn call(
            &mut self,
            name: &str,
            mut args: Vec<BehaviorNode>,
        ) -> Result<BehaviorNode, String> {
            let u1 = |op: UnaryOp, args: &mut Vec<BehaviorNode>| -> Result<BehaviorNode, String> {
                if args.len() != 1 {
                    return Err(format!("{name}() takes 1 argument"));
                }
                Ok(BehaviorNode::UnaryFn {
                    op,
                    arg: Box::new(args.remove(0)),
                })
            };
            let b2 = |op: BinaryOp, args: &mut Vec<BehaviorNode>| -> Result<BehaviorNode, String> {
                if args.len() != 2 {
                    return Err(format!("{name}() takes 2 arguments"));
                }
                let a = args.remove(0);
                let b = args.remove(0);
                Ok(BehaviorNode::BinaryFn {
                    op,
                    a: Box::new(a),
                    b: Box::new(b),
                })
            };
            match name {
                "abs" => u1(UnaryOp::Abs, &mut args),
                "sqrt" => u1(UnaryOp::Sqrt, &mut args),
                "exp" => u1(UnaryOp::Exp, &mut args),
                "ln" | "log" => u1(UnaryOp::Ln, &mut args),
                "log10" => u1(UnaryOp::Log10, &mut args),
                "sin" => u1(UnaryOp::Sin, &mut args),
                "cos" => u1(UnaryOp::Cos, &mut args),
                "tan" => u1(UnaryOp::Tan, &mut args),
                "asin" | "arcsin" => u1(UnaryOp::Asin, &mut args),
                "acos" | "arccos" => u1(UnaryOp::Acos, &mut args),
                "atan" | "arctan" => u1(UnaryOp::Atan, &mut args),
                "sinh" => u1(UnaryOp::Sinh, &mut args),
                "cosh" => u1(UnaryOp::Cosh, &mut args),
                "tanh" => u1(UnaryOp::Tanh, &mut args),
                "sgn" | "sign" => u1(UnaryOp::Sgn, &mut args),
                "u" | "step" => u1(UnaryOp::Step, &mut args),
                "uramp" => u1(UnaryOp::Uramp, &mut args),
                "floor" => u1(UnaryOp::Floor, &mut args),
                "ceil" => u1(UnaryOp::Ceil, &mut args),
                "min" => b2(BinaryOp::Min, &mut args),
                "max" => b2(BinaryOp::Max, &mut args),
                "atan2" => b2(BinaryOp::Atan2, &mut args),
                "hypot" => b2(BinaryOp::Hypot, &mut args),
                "pow" => {
                    if args.len() != 2 {
                        return Err("pow() takes 2 arguments".to_string());
                    }
                    let a = args.remove(0);
                    let b = args.remove(0);
                    Ok(BehaviorNode::Pow(Box::new(a), Box::new(b)))
                }
                "pwr" => b2(BinaryOp::Pwr, &mut args),
                "pwrs" => b2(BinaryOp::Pwrs, &mut args),
                "if" | "ternary_fcn" => {
                    if args.len() != 3 {
                        return Err("if() takes 3 arguments".to_string());
                    }
                    let c = args.remove(0);
                    let t = args.remove(0);
                    let e = args.remove(0);
                    Ok(BehaviorNode::Ternary {
                        cond: Box::new(c),
                        then_br: Box::new(t),
                        else_br: Box::new(e),
                    })
                }
                "limit" => {
                    if args.len() != 3 {
                        return Err("limit() takes 3 arguments".to_string());
                    }
                    let x = args.remove(0);
                    let lo = args.remove(0);
                    let hi = args.remove(0);
                    Ok(BehaviorNode::Limit {
                        x: Box::new(x),
                        lo: Box::new(lo),
                        hi: Box::new(hi),
                    })
                }
                _ => Err(format!("unknown function `{name}` in behavioral source")),
            }
        }
    }

    let mut parser = BParser {
        toks: &toks,
        pos: 0,
        params,
        node_lookup,
        vsrc_branch_lookup,
        deps: Vec::new(),
    };
    let expr = parser
        .ternary(0)
        .map_err(|e| SimError::TopologyError(format!("{e} in `{src}`")))?;
    if parser.pos != toks.len() {
        return Err(SimError::TopologyError(format!(
            "unexpected trailing text in behavioral expression `{src}`"
        )));
    }
    Ok((expr, parser.deps))
}

// =========================================================================================================
// 5. Lossless Transmission Line (`T`: Bergeron Method of Characteristics)
// =========================================================================================================

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LosslessTline {
    pub name: String,
    pub p1_pos: usize,
    pub p1_neg: usize,
    pub p2_pos: usize,
    pub p2_neg: usize,
    pub br1: usize,
    pub br2: usize,
    pub z0: f64,
    pub td: f64,
    /// Matrix stamp buffer indices:
    /// - At DC: `v1 - v2 = 0` (`dc_eq1 = 1.0`, `tran_eq1 = 0.0`), `i1 + i2 = 0` (`dc_eq2 = 1.0`, `tran_eq2 = 0.0`)
    /// - At Tran: `v1 - Z0*i1 = h1(t)`, `v2 - Z0*i2 = h2(t)` (`tran_v = 1.0`, `tran_z = Z0`)
    pub dc_mode_idx: u32,
    pub tran_v_idx: u32,
    pub tran_z_idx: u32,
    pub rhs1_idx: u32,
    pub rhs2_idx: u32,
    /// History samples `(t, e12 = v1 + Z0*i1, e21 = v2 + Z0*i2)` in ascending time order.
    pub history: Vec<(f64, f64, f64)>,
}

impl LosslessTline {
    pub fn start(&mut self, x: &[f64]) {
        let v1 = DeviceSoaBuffer::node_voltage(x, self.p1_pos)
            - DeviceSoaBuffer::node_voltage(x, self.p1_neg);
        let v2 = DeviceSoaBuffer::node_voltage(x, self.p2_pos)
            - DeviceSoaBuffer::node_voltage(x, self.p2_neg);
        let i1 = x[self.br1];
        let i2 = x[self.br2];
        let e12 = v1 + self.z0 * i1;
        let e21 = v2 + self.z0 * i2;
        self.history.clear();
        self.history.push((0.0, e12, e21));
    }

    pub fn commit(&mut self, t: f64, x: &[f64]) {
        let v1 = DeviceSoaBuffer::node_voltage(x, self.p1_pos)
            - DeviceSoaBuffer::node_voltage(x, self.p1_neg);
        let v2 = DeviceSoaBuffer::node_voltage(x, self.p2_pos)
            - DeviceSoaBuffer::node_voltage(x, self.p2_neg);
        let i1 = x[self.br1];
        let i2 = x[self.br2];
        let e12 = v1 + self.z0 * i1;
        let e21 = v2 + self.z0 * i2;
        if let Some(last) = self.history.last_mut() {
            if (last.0 - t).abs() <= 1e-18 * t.abs().max(1.0) {
                *last = (t, e12, e21);
                return;
            }
        }
        self.history.push((t, e12, e21));
    }

    #[inline]
    fn sample_at(&self, tau: f64) -> (f64, f64) {
        let Some(&(t0, e12_0, e21_0)) = self.history.first() else {
            return (0.0, 0.0);
        };
        if tau <= t0 || self.history.len() == 1 {
            return (e12_0, e21_0);
        }
        let k = self.history.partition_point(|s| s.0 < tau);
        if k == 0 {
            return (e12_0, e21_0);
        }
        if k >= self.history.len() {
            let &(_, a, b) = self.history.last().unwrap();
            return (a, b);
        }
        let (ta, e12_a, e21_a) = self.history[k - 1];
        let (tb, e12_b, e21_b) = self.history[k];
        let dt = tb - ta;
        if dt <= 0.0 {
            return (e12_b, e21_b);
        }
        let w = (tau - ta) / dt;
        (e12_a + w * (e12_b - e12_a), e21_a + w * (e21_b - e21_a))
    }

    pub fn evaluate(&self, transient: bool, t: f64, cond: &mut [f64], rhs: &mut [f64]) {
        if !transient {
            cond[self.dc_mode_idx as usize] = 1.0;
            cond[self.tran_v_idx as usize] = 0.0;
            cond[self.tran_z_idx as usize] = 0.0;
            rhs[self.rhs1_idx as usize] = 0.0;
            rhs[self.rhs2_idx as usize] = 0.0;
        } else {
            let (e12_del, e21_del) = self.sample_at(t - self.td);
            cond[self.dc_mode_idx as usize] = 0.0;
            cond[self.tran_v_idx as usize] = 1.0;
            cond[self.tran_z_idx as usize] = self.z0;
            // Eq 1: v1 - Z0*i1 = e21(t - td)
            // Eq 2: v2 - Z0*i2 = e12(t - td)
            rhs[self.rhs1_idx as usize] = e21_del;
            rhs[self.rhs2_idx as usize] = e12_del;
        }
    }
}

// =========================================================================================================
// 6. Lossy Transmission Line (`O` / `.model LTRA`: Exact Roychowdhury-Pederson Bessel Convolution)
// =========================================================================================================

/// Exponentially-scaled modified Bessel function $e^{-x} I_0(x)$ for $x \ge 0$ (accurate to `< 1e-14`).
#[inline]
pub fn bessel_i0_scaled(x: f64) -> f64 {
    let ax = x.abs();
    if ax < 15.0 {
        // Power series for small/moderate x: sum_{k=0} ((x/2)^2k / (k!)^2) * exp(-x)
        let half = 0.5 * ax;
        let h2 = half * half;
        let mut term = 1.0;
        let mut sum = 1.0;
        for k in 1..=60 {
            let kf = k as f64;
            term *= h2 / (kf * kf);
            sum += term;
            if term <= sum * 1e-16 {
                break;
            }
        }
        sum * (-ax).exp()
    } else {
        // Asymptotic expansion: 1/sqrt(2*pi*x) * sum_{k=0}^10 a_k / x^k
        let inv_8x = 1.0 / (8.0 * ax);
        let mut term = 1.0;
        let mut sum = 1.0;
        for k in 1..=12 {
            let m = (2 * k - 1) as f64;
            term *= (m * m) * inv_8x / (k as f64);
            sum += term;
            if term.abs() <= sum * 1e-16 {
                break;
            }
        }
        sum / (2.0 * std::f64::consts::PI * ax).sqrt()
    }
}

/// Exponentially-scaled modified Bessel function $e^{-x} I_1(x)$ for $x \ge 0$ (accurate to `< 1e-14`).
#[inline]
pub fn bessel_i1_scaled(x: f64) -> f64 {
    let ax = x.abs();
    let res = if ax < 15.0 {
        let half = 0.5 * ax;
        let h2 = half * half;
        let mut term = half;
        let mut sum = half;
        for k in 1..=60 {
            let kf = k as f64;
            term *= h2 / (kf * (kf + 1.0));
            sum += term;
            if term <= sum * 1e-16 {
                break;
            }
        }
        sum * (-ax).exp()
    } else {
        let inv_8x = 1.0 / (8.0 * ax);
        let mut term = 1.0;
        let mut sum = 1.0;
        for k in 1..=12 {
            let m = (2 * k - 1) as f64;
            term *= (m * m - 4.0) * inv_8x / (k as f64);
            sum += term;
            if term.abs() <= sum * 1e-16 {
                break;
            }
        }
        sum / (2.0 * std::f64::consts::PI * ax).sqrt()
    };
    if x < 0.0 {
        -res
    } else {
        res
    }
}

/// Compiled LTRA lossy transmission line (`O<name> p1+ p1- p2+ p2- <model>`).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LossyTline {
    pub name: String,
    pub p1_pos: usize,
    pub p1_neg: usize,
    pub p2_pos: usize,
    pub p2_neg: usize,
    pub br1: usize,
    pub br2: usize,
    /// Per-unit-length parameters and length.
    pub r: f64,
    pub l: f64,
    pub c: f64,
    pub g: f64,
    pub len: f64,
    /// Derived RLC parameters: `y0 = sqrt(C/L)`, `td = len * sqrt(L*C)`, `alpha = 0.5*(R/L + G/C)`, `beta = 0.5*(R/L - G/C)`.
    pub y0: f64,
    pub td: f64,
    pub alpha: f64,
    pub beta: f64,
    /// Matrix stamp buffer slots (2 branch equations):
    /// - DC (G=0): Eq 1: `v1 - v2 - (R*len)*i1 = 0`, Eq 2: `i1 + i2 = 0`
    ///   (or general DC with G>0: `v1 - cosh(gl)*v2 + Zdc*sinh(gl)*i2 = 0`, `i1 - (1/Zdc)*sinh(gl)*v2 + cosh(gl)*i2 = 0`)
    /// - Tran (RLC/RLGC): Eq 1: `g_diag * v1 - i1 = rhs1`, Eq 2: `g_diag * v2 - i2 = rhs2`
    pub eq1_v1_idx: u32,
    pub eq1_v2_idx: u32,
    pub eq1_i1_idx: u32,
    pub eq1_i2_idx: u32,
    pub eq2_v1_idx: u32,
    pub eq2_v2_idx: u32,
    pub eq2_i1_idx: u32,
    pub eq2_i2_idx: u32,
    pub rhs1_idx: u32,
    pub rhs2_idx: u32,
    /// DC operating point `(v1_0, v2_0, i1_0, i2_0)` for deviation-form exact convolution.
    pub dc_state: [f64; 4],
    /// Accepted history samples `(t, dv1, dv2, di1, di2)` relative to `dc_state`.
    pub history: Vec<[f64; 5]>,
}

impl LossyTline {
    /// Impulse response $h_1(\tau)$ for $\tau \ge 0$ (`Y_c(s)/Y_0 - 1`):
    /// $h_1(\tau) = -\beta e^{-\alpha \tau} [I_0(\beta \tau) - I_1(\beta \tau)]$.
    #[inline]
    fn h1(&self, tau: f64) -> f64 {
        let bt = self.beta.abs() * tau;
        let damp = (-(self.alpha - self.beta.abs()) * tau).exp();
        let i0s = bessel_i0_scaled(bt);
        let i1s = bessel_i1_scaled(bt);
        let sgn = if self.beta >= 0.0 { 1.0 } else { -1.0 };
        -self.beta * damp * (i0s - sgn * i1s)
    }

    /// Impulse response $h_2(\tau)$ for $\tau \ge T_D$ (continuous part of $e^{-\gamma\ell}$):
    /// $h_2(\tau) = \frac{|\beta| T_D}{\sqrt{\tau^2 - T_D^2}} e^{-\alpha\tau} I_1(|\beta|\sqrt{\tau^2 - T_D^2})$.
    #[inline]
    fn h2(&self, tau: f64) -> f64 {
        let d2 = tau * tau - self.td * self.td;
        let b_abs = self.beta.abs();
        if d2 <= 1e-30 * self.td * self.td {
            return 0.5 * b_abs * b_abs * self.td * (-self.alpha * self.td).exp();
        }
        let s = d2.sqrt();
        let arg = b_abs * s;
        let damp = (arg - self.alpha * tau).exp();
        (b_abs * self.td / s) * damp * bessel_i1_scaled(arg)
    }

    /// Impulse response $h_3(\tau)$ for $\tau \ge T_D$ (continuous part of $e^{-\gamma\ell} Y_c(s)/Y_0$):
    /// $h_3(\tau) = e^{-\alpha\tau} \left[ \frac{|\beta|\tau}{\sqrt{\tau^2-T_D^2}} I_1(|\beta|\sqrt{\tau^2-T_D^2}) - \beta I_0(|\beta|\sqrt{\tau^2-T_D^2}) \right]$.
    #[inline]
    fn h3(&self, tau: f64) -> f64 {
        let d2 = tau * tau - self.td * self.td;
        let b_abs = self.beta.abs();
        if d2 <= 1e-30 * self.td * self.td {
            let damp = (-self.alpha * self.td).exp();
            return damp * (0.5 * b_abs * b_abs * self.td - self.beta);
        }
        let s = d2.sqrt();
        let arg = b_abs * s;
        let damp = (arg - self.alpha * tau).exp();
        damp * ((b_abs * tau / s) * bessel_i1_scaled(arg) - self.beta * bessel_i0_scaled(arg))
    }

    pub fn start(&mut self, x: &[f64]) {
        let v1 = DeviceSoaBuffer::node_voltage(x, self.p1_pos)
            - DeviceSoaBuffer::node_voltage(x, self.p1_neg);
        let v2 = DeviceSoaBuffer::node_voltage(x, self.p2_pos)
            - DeviceSoaBuffer::node_voltage(x, self.p2_neg);
        let i1 = x[self.br1];
        let i2 = x[self.br2];
        self.dc_state = [v1, v2, i1, i2];
        self.history.clear();
        self.history.push([0.0, 0.0, 0.0, 0.0, 0.0]);
    }

    pub fn commit(&mut self, t: f64, x: &[f64]) {
        let v1 = DeviceSoaBuffer::node_voltage(x, self.p1_pos)
            - DeviceSoaBuffer::node_voltage(x, self.p1_neg);
        let v2 = DeviceSoaBuffer::node_voltage(x, self.p2_pos)
            - DeviceSoaBuffer::node_voltage(x, self.p2_neg);
        let i1 = x[self.br1];
        let i2 = x[self.br2];
        let sample = [
            t,
            v1 - self.dc_state[0],
            v2 - self.dc_state[1],
            i1 - self.dc_state[2],
            i2 - self.dc_state[3],
        ];
        if let Some(last) = self.history.last_mut() {
            if (last[0] - t).abs() <= 1e-18 * t.abs().max(1.0) {
                *last = sample;
                return;
            }
        }
        self.history.push(sample);
    }

    #[inline]
    fn sample_dev(&self, tau: f64) -> [f64; 4] {
        if tau <= 0.0 || self.history.is_empty() {
            return [0.0; 4];
        }
        let k = self.history.partition_point(|s| s[0] < tau);
        if k == 0 {
            return [0.0; 4];
        }
        if k >= self.history.len() {
            let last = self.history[self.history.len() - 1];
            return [last[1], last[2], last[3], last[4]];
        }
        let a = self.history[k - 1];
        let b = self.history[k];
        let dt = b[0] - a[0];
        if dt <= 0.0 {
            return [b[1], b[2], b[3], b[4]];
        }
        let w = (tau - a[0]) / dt;
        [
            a[1] + w * (b[1] - a[1]),
            a[2] + w * (b[2] - a[2]),
            a[3] + w * (b[3] - a[3]),
            a[4] + w * (b[4] - a[4]),
        ]
    }

    pub fn evaluate(&self, transient: bool, t: f64, cond: &mut [f64], rhs: &mut [f64]) {
        if !transient {
            // Exact DC 2-port equations
            let r_tot = self.r * self.len;
            let g_tot = self.g * self.len;
            if g_tot <= 0.0 {
                // Eq 1: v1 - v2 - (R*len)*i1 = 0
                // Eq 2: i1 + i2 = 0
                cond[self.eq1_v1_idx as usize] = 1.0;
                cond[self.eq1_v2_idx as usize] = -1.0;
                cond[self.eq1_i1_idx as usize] = -r_tot;
                cond[self.eq1_i2_idx as usize] = 0.0;
                cond[self.eq2_v1_idx as usize] = 0.0;
                cond[self.eq2_v2_idx as usize] = 0.0;
                cond[self.eq2_i1_idx as usize] = 1.0;
                cond[self.eq2_i2_idx as usize] = 1.0;
            } else if r_tot <= 0.0 {
                // Pure shunt conductance G*len: v1 - v2 = 0, i1 + i2 - G*len*v1 = 0
                cond[self.eq1_v1_idx as usize] = 1.0;
                cond[self.eq1_v2_idx as usize] = -1.0;
                cond[self.eq1_i1_idx as usize] = 0.0;
                cond[self.eq1_i2_idx as usize] = 0.0;
                cond[self.eq2_v1_idx as usize] = -g_tot;
                cond[self.eq2_v2_idx as usize] = 0.0;
                cond[self.eq2_i1_idx as usize] = 1.0;
                cond[self.eq2_i2_idx as usize] = 1.0;
            } else {
                // General hyperbolic DC ABCD:
                // v1 - cosh(gl)*v2 + Zdc*sinh(gl)*i2 = 0
                // i1 - (1/Zdc)*sinh(gl)*v2 + cosh(gl)*i2 = 0
                let gl = (r_tot * g_tot).sqrt();
                let z_dc = (self.r / self.g).sqrt();
                let ch = gl.cosh();
                let sh = gl.sinh();
                cond[self.eq1_v1_idx as usize] = 1.0;
                cond[self.eq1_v2_idx as usize] = -ch;
                cond[self.eq1_i1_idx as usize] = 0.0;
                cond[self.eq1_i2_idx as usize] = z_dc * sh;
                cond[self.eq2_v1_idx as usize] = 0.0;
                cond[self.eq2_v2_idx as usize] = -sh / z_dc;
                cond[self.eq2_i1_idx as usize] = 1.0;
                cond[self.eq2_i2_idx as usize] = ch;
            }
            rhs[self.rhs1_idx as usize] = 0.0;
            rhs[self.rhs2_idx as usize] = 0.0;
            return;
        }

        // Transient: exact trapezoidal convolution over accepted history samples in deviation form.
        // Eq 1: y_diag * dv1(t) - di1(t) = -y0 * conv_h1_past(dv1) + e^{-alpha*T}[y0*dv2(t-T) + di2(t-T)]
        //                                  + conv_h2(di2) + y0 * conv_h3(dv2)
        // Eq 2: symmetric with 1 <-> 2.
        let t_prev = self.history.last().map_or(0.0, |s| s[0]);
        let h_cur = (t - t_prev).max(0.0);
        let h1_0 = self.h1(0.0); // = -beta
        let y_diag = self.y0 * (1.0 + 0.5 * h_cur * h1_0);

        let mut c1_v1 = 0.0_f64;
        let mut c1_v2 = 0.0_f64;
        // Contribution of last accepted point to the current interval [t_prev, t]
        if let Some(last) = self.history.last() {
            if h_cur > 0.0 {
                let h1_prev = self.h1(h_cur);
                c1_v1 += 0.5 * h_cur * h1_prev * last[1];
                c1_v2 += 0.5 * h_cur * h1_prev * last[2];
            }
        }
        // Past intervals [t_k, t_{k+1}] for h1 convolution over [0, t_prev]
        for win in self.history.windows(2) {
            let (a, b) = (win[0], win[1]);
            let dt = b[0] - a[0];
            if dt <= 0.0 {
                continue;
            }
            let ha = self.h1(t - a[0]);
            let hb = self.h1(t - b[0]);
            c1_v1 += 0.5 * dt * (ha * a[1] + hb * b[1]);
            c1_v2 += 0.5 * dt * (ha * a[2] + hb * b[2]);
        }

        // Delayed impulse + h2/h3 convolutions over u in [0, t - td] (tau = t - u >= td)
        let atten = (-self.alpha * self.td).exp();
        let t_del = t - self.td;
        let mut rhs1_dev = -self.y0 * c1_v1;
        let mut rhs2_dev = -self.y0 * c1_v2;
        if t_del > 0.0 {
            let d_del = self.sample_dev(t_del);
            rhs1_dev += atten * (self.y0 * d_del[1] + d_del[3]);
            rhs2_dev += atten * (self.y0 * d_del[0] + d_del[2]);

            // Integrate u from 0 to t_del using existing history knots plus exact endpoint t_del
            let mut c2_i2 = 0.0_f64;
            let mut c2_i1 = 0.0_f64;
            let mut c3_v2 = 0.0_f64;
            let mut c3_v1 = 0.0_f64;

            let n_hist = self.history.len();
            let mut prev = self.history[0];
            for idx in 1..=n_hist {
                let cur = if idx < n_hist && self.history[idx][0] < t_del {
                    self.history[idx]
                } else {
                    [t_del, d_del[0], d_del[1], d_del[2], d_del[3]]
                };
                let dt = cur[0] - prev[0];
                if dt > 0.0 {
                    let tau_a = t - prev[0];
                    let tau_b = t - cur[0];
                    let h2a = self.h2(tau_a);
                    let h2b = self.h2(tau_b);
                    let h3a = self.h3(tau_a);
                    let h3b = self.h3(tau_b);
                    c2_i1 += 0.5 * dt * (h2a * prev[3] + h2b * cur[3]);
                    c2_i2 += 0.5 * dt * (h2a * prev[4] + h2b * cur[4]);
                    c3_v1 += 0.5 * dt * (h3a * prev[1] + h3b * cur[1]);
                    c3_v2 += 0.5 * dt * (h3a * prev[2] + h3b * cur[2]);
                }
                if idx >= n_hist || self.history[idx][0] >= t_del {
                    break;
                }
                prev = cur;
            }
            rhs1_dev += c2_i2 + self.y0 * c3_v2;
            rhs2_dev += c2_i1 + self.y0 * c3_v1;
        }

        // Convert from deviation form `y_diag * (v - v0) - (i - i0) = rhs_dev` back to total variables:
        // `y_diag * v - i = rhs_dev + y_diag * v0 - i0`.
        cond[self.eq1_v1_idx as usize] = y_diag;
        cond[self.eq1_v2_idx as usize] = 0.0;
        cond[self.eq1_i1_idx as usize] = -1.0;
        cond[self.eq1_i2_idx as usize] = 0.0;

        cond[self.eq2_v1_idx as usize] = 0.0;
        cond[self.eq2_v2_idx as usize] = y_diag;
        cond[self.eq2_i1_idx as usize] = 0.0;
        cond[self.eq2_i2_idx as usize] = -1.0;

        rhs[self.rhs1_idx as usize] = rhs1_dev + y_diag * self.dc_state[0] - self.dc_state[2];
        rhs[self.rhs2_idx as usize] = rhs2_dev + y_diag * self.dc_state[1] - self.dc_state[3];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bessel_scaled_matches_reference_values() {
        // I0(0) = 1, I1(0) = 0
        assert!((bessel_i0_scaled(0.0) - 1.0).abs() < 1e-15);
        assert!(bessel_i1_scaled(0.0).abs() < 1e-15);
        // At x = 1: I0(1) = 1.2660658777520084, I1(1) = 0.5651591039924851
        assert!((bessel_i0_scaled(1.0) * 1.0_f64.exp() - 1.266_065_877_752_008_4).abs() < 1e-14);
        assert!((bessel_i1_scaled(1.0) * 1.0_f64.exp() - 0.565_159_103_992_485_1).abs() < 1e-14);
        // Continuity across x = 15 transition
        let i0_lo = bessel_i0_scaled(14.999999);
        let i0_hi = bessel_i0_scaled(15.000001);
        assert!((i0_lo - i0_hi).abs() < 1e-7);
        let i1_lo = bessel_i1_scaled(14.999999);
        let i1_hi = bessel_i1_scaled(15.000001);
        assert!((i1_lo - i1_hi).abs() < 1e-7);
    }

    #[test]
    fn behavior_expr_ad_matches_finite_difference() {
        let params = FxHashMap::default();
        let nodes = |name: &str| match name {
            "in" => Some(1),
            "out" => Some(2),
            "0" => Some(0),
            _ => None,
        };
        let vsrcs = |_: &str| None;
        let (expr, deps) = compile_behavior_expr(
            "1m * v(in) * v(in) + sin(v(in, out))",
            &params,
            &nodes,
            &vsrcs,
        )
        .unwrap();
        assert_eq!(deps, vec![0, 1]);
        let vals = [2.0, 0.5];
        let d = expr.eval_dual(&vals, 0.0);
        let expected_v = 1e-3 * 4.0 + (1.5_f64).sin();
        let expected_g0 = 2e-3 * 2.0 + (1.5_f64).cos();
        let expected_g1 = -(1.5_f64).cos();
        assert!((d.val - expected_v).abs() < 1e-14);
        assert!((d.grad[0] - expected_g0).abs() < 1e-14);
        assert!((d.grad[1] - expected_g1).abs() < 1e-14);
    }
}
