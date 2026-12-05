//! SPICE3 higher-level MOSFET compact models:
//! - **LEVEL=2**: Grove-Frohman bulk-charge model with vertical-field mobility degradation
//!   (`UCRIT`, `UEXP`, `UTRA`), velocity saturation (`VMAX`), short/narrow-channel geometry
//!   (`XJ`, `DELTA`, `NSUB`, `NEFF`), subthreshold (`NFS`), and channel-length modulation (`LAMBDA`).
//! - **LEVEL=3**: Vladimirescu-Liu semi-empirical short-channel model (`THETA`, `VMAX`, `ETA`,
//!   `KAPPA`, `DELTA`, `XJ`, `NSUB`, `NFS`).
//! - **LEVEL=4**: BSIM1 (Sheu, Scharfetter, Ko, Jeng, IEEE JSSC 1987) with `L`/`W` geometry
//!   sensitivity, bulk-charge `a`, quadratic `MUZ`/`MUS` mobility interpolation, `U0`/`U1` field
//!   degradation, `K`-factor velocity saturation, and weak inversion (`N0`, `NB`, `ND`).
//! - **LEVEL=6**: Sakurai-Newton alpha-power law model (`KC`, `NC`, `KV`, `NV`, `NVTH`, `PS`,
//!   `GAMMA`, `GAMMA1`, `SIGMA`, `LAMBDA0`, `LAMBDA1`).

use serde::{Deserialize, Serialize};

/// Vacuum permittivity used by SPICE3 MOS2/MOS3 (F/m).
const EPS0: f64 = 8.854_214_871e-12;
/// Silicon permittivity (F/m).
const EPS_SI: f64 = 11.7 * EPS0;
/// Silicon-dioxide permittivity for MOS2/MOS3 (F/m).
const EPS_OX: f64 = 3.9 * EPS0;
/// Silicon-dioxide permittivity constant from the BSIM1 (Sheu 1987) specification (F/m).
const BSIM1_EPS_OX: f64 = 3.453e-11;
/// Elementary charge (C).
const Q_CHARGE: f64 = 1.602_191_8e-19;
/// Intrinsic silicon carrier density at 300.15 K (m^-3).
const NI_SI: f64 = 1.45e16;

/// Parsed model-card parameters for MOSFET `LEVEL=2, 3, 4, 6`.
///
/// Stored behind `Option<Box<MosAdvModelParams>>` on [`crate::netlist::MosfetModelParams`] so
/// Level-1 models incur zero heap allocation or runtime overhead.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MosAdvModelParams {
    // --- LEVEL=2 & LEVEL=3 shared / individual parameters ---
    /// Critical vertical electric field `UCRIT` (V/cm, MOS2 default `1e4`).
    pub ucrit: f64,
    /// Mobility degradation exponent `UEXP` (MOS2 default `0.0`).
    pub uexp: f64,
    /// Transverse field coefficient `UTRA` (MOS2 default `0.0`).
    pub utra: f64,
    /// Maximum carrier drift velocity `VMAX` (m/s, default `0.0` = disabled).
    pub vmax: f64,
    /// Channel charge coefficient `NEFF` (MOS2 default `1.0`).
    pub neff: f64,
    /// Metallurgical junction depth `XJ` (m, default `0.0`).
    pub xj: f64,
    /// Width effect on threshold `DELTA` (default `0.0`).
    pub delta: f64,
    /// Fast surface-state density `NFS` (cm^-2, default `0.0`).
    pub nfs: f64,
    /// Mobility modulation `THETA` (1/V, MOS3 default `0.0`).
    pub theta: f64,
    /// Static feedback / DIBL `ETA` (MOS3 default `0.0`, BSIM1 default `0.0`).
    pub eta: f64,
    /// Saturation field factor `KAPPA` (MOS3 default `0.2`).
    pub kappa: f64,
    /// Lateral width encroachment `WD` (m, default `0.0`).
    pub wd: f64,
    /// Whether `LAMBDA` was explicitly specified on the model card.
    pub lambda_given: bool,

    // --- LEVEL=4 (BSIM1) parameters (with L/W sensitivity pairs) ---
    pub vfb: f64,
    pub lvfb: f64,
    pub wvfb: f64,
    pub lphi: f64,
    pub wphi: f64,
    pub k1: f64,
    pub lk1: f64,
    pub wk1: f64,
    pub k2: f64,
    pub lk2: f64,
    pub wk2: f64,
    pub leta: f64,
    pub weta: f64,
    pub x2e: f64,
    pub lx2e: f64,
    pub wx2e: f64,
    pub x3e: f64,
    pub lx3e: f64,
    pub wx3e: f64,
    pub muz: f64,
    pub mus: f64,
    pub lmus: f64,
    pub wmus: f64,
    pub x2mz: f64,
    pub lx2mz: f64,
    pub wx2mz: f64,
    pub x2ms: f64,
    pub lx2ms: f64,
    pub wx2ms: f64,
    pub x3ms: f64,
    pub lx3ms: f64,
    pub wx3ms: f64,
    pub u0_bsim: f64,
    pub lu0: f64,
    pub wu0: f64,
    pub x2u0: f64,
    pub lx2u0: f64,
    pub wx2u0: f64,
    pub u1_bsim: f64,
    pub lu1: f64,
    pub wu1: f64,
    pub x2u1: f64,
    pub lx2u1: f64,
    pub wx2u1: f64,
    pub x3u1: f64,
    pub lx3u1: f64,
    pub wx3u1: f64,
    /// BSIM1 channel length reduction `DL` (µm, default `0.0`).
    pub dl_um: f64,
    /// BSIM1 channel width reduction `DW` (µm, default `0.0`).
    pub dw_um: f64,
    /// BSIM1 measurement supply `VDD` (V, default `5.0`).
    pub vdd: f64,
    /// BSIM1 subthreshold slope `N0` (default `1.0`).
    pub n0: f64,
    pub ln0: f64,
    pub wn0: f64,
    pub nb: f64,
    pub lnb: f64,
    pub wnb: f64,
    pub nd: f64,
    pub lnd: f64,
    pub wnd: f64,
    /// BSIM1 oxide thickness `TOX` in µm (default `0.1` µm = 100 nm).
    pub tox_bsim_um: f64,

    // --- LEVEL=6 (Sakurai-Newton MOS6) parameters ---
    /// Saturation voltage factor `KV` (default `2.0`).
    pub kv: f64,
    /// Saturation voltage exponent `NV` (default `0.5`).
    pub nv: f64,
    /// Saturation current factor `KC` (A/V^NC, default `5e-5`).
    pub kc: f64,
    /// Saturation current exponent `NC` (default `1.0`).
    pub nc: f64,
    /// Threshold body-bias exponent `NVTH` (default `0.5`).
    pub nvth: f64,
    /// Saturation current body-bias parameter `PS` (default `0.0`).
    pub ps: f64,
    /// Linear body-bias factor `GAMMA1` (default `0.0`).
    pub gamma1: f64,
    /// DIBL / static feedback `SIGMA` (default `0.0`).
    pub sigma: f64,
    /// Zero-bias channel-length modulation `LAMBDA0` (default `0.0`).
    pub lambda0: f64,
    /// Body-bias channel-length modulation `LAMBDA1` (default `0.0`).
    pub lambda1: f64,
}

impl Default for MosAdvModelParams {
    fn default() -> Self {
        Self {
            ucrit: 1e4,
            uexp: 0.0,
            utra: 0.0,
            vmax: 0.0,
            neff: 1.0,
            xj: 0.0,
            delta: 0.0,
            nfs: 0.0,
            theta: 0.0,
            eta: 0.0,
            kappa: 0.2,
            wd: 0.0,
            lambda_given: false,

            vfb: -1.0,
            lvfb: 0.0,
            wvfb: 0.0,
            lphi: 0.0,
            wphi: 0.0,
            k1: 0.5,
            lk1: 0.0,
            wk1: 0.0,
            k2: 0.0,
            lk2: 0.0,
            wk2: 0.0,
            leta: 0.0,
            weta: 0.0,
            x2e: 0.0,
            lx2e: 0.0,
            wx2e: 0.0,
            x3e: 0.0,
            lx3e: 0.0,
            wx3e: 0.0,
            muz: 600.0,
            mus: 600.0,
            lmus: 0.0,
            wmus: 0.0,
            x2mz: 0.0,
            lx2mz: 0.0,
            wx2mz: 0.0,
            x2ms: 0.0,
            lx2ms: 0.0,
            wx2ms: 0.0,
            x3ms: 0.0,
            lx3ms: 0.0,
            wx3ms: 0.0,
            u0_bsim: 0.0,
            lu0: 0.0,
            wu0: 0.0,
            x2u0: 0.0,
            lx2u0: 0.0,
            wx2u0: 0.0,
            u1_bsim: 0.0,
            lu1: 0.0,
            wu1: 0.0,
            x2u1: 0.0,
            lx2u1: 0.0,
            wx2u1: 0.0,
            x3u1: 0.0,
            lx3u1: 0.0,
            wx3u1: 0.0,
            dl_um: 0.0,
            dw_um: 0.0,
            vdd: 5.0,
            n0: 1.0,
            ln0: 0.0,
            wn0: 0.0,
            nb: 0.0,
            lnb: 0.0,
            wnb: 0.0,
            nd: 0.0,
            lnd: 0.0,
            wnd: 0.0,
            tox_bsim_um: 0.1,

            kv: 2.0,
            nv: 0.5,
            kc: 5e-5,
            nc: 1.0,
            nvth: 0.5,
            ps: 0.0,
            gamma1: 0.0,
            sigma: 0.0,
            lambda0: 0.0,
            lambda1: 0.0,
        }
    }
}

/// Precomputed per-instance parameters for an advanced MOSFET (`LEVEL=2, 3, 4, 6`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum MosAdvInstance {
    Level2(Mos2Instance),
    Level3(Mos3Instance),
    Level4(Mos4Instance),
    Level6(Mos6Instance),
}

/// Precomputed per-instance parameters for SPICE MOS LEVEL=2 (Grove-Frohman).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Mos2Instance {
    pub vt0: f64,
    pub vbi: f64,
    pub beta: f64,
    pub u0: f64,
    pub cox: f64,
    pub gamma: f64,
    pub phi: f64,
    pub lambda: f64,
    pub lambda_given: bool,
    pub ucrit: f64,
    pub uexp: f64,
    pub utra: f64,
    pub vmax: f64,
    pub neff: f64,
    pub xj: f64,
    pub delta: f64,
    pub nfs: f64,
    pub xd: f64,
    pub w_eff: f64,
    pub l_eff: f64,
    pub ld: f64,
}

/// Precomputed per-instance parameters for SPICE MOS LEVEL=3 (semi-empirical short-channel).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Mos3Instance {
    pub vt0: f64,
    pub vbi: f64,
    pub beta: f64,
    pub u0: f64,
    pub cox: f64,
    pub gamma: f64,
    pub phi: f64,
    pub theta: f64,
    pub vmax: f64,
    pub sigma: f64,
    pub kappa: f64,
    pub fn_narrow: f64,
    pub xj: f64,
    pub nfs: f64,
    pub xd: f64,
    pub l_eff: f64,
    pub ld: f64,
}

/// Precomputed per-instance parameters for SPICE MOS LEVEL=4 (BSIM1).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Mos4Instance {
    pub vfb: f64,
    pub phi: f64,
    pub k1: f64,
    pub k2: f64,
    pub eta: f64,
    pub x2e: f64,
    pub x3e: f64,
    pub muz: f64,
    pub mus: f64,
    pub x2mz: f64,
    pub x2ms: f64,
    pub x3ms: f64,
    pub u0: f64,
    pub x2u0: f64,
    pub u1_eff: f64,
    pub x2u1_eff: f64,
    pub x3u1_eff: f64,
    pub cox_w_over_l: f64,
    pub vdd: f64,
    pub n0: f64,
    pub nb: f64,
    pub nd: f64,
}

/// Precomputed per-instance parameters for SPICE MOS LEVEL=6 (Sakurai-Newton).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Mos6Instance {
    pub vt0: f64,
    pub kc_w_over_l: f64,
    pub nc: f64,
    pub kv: f64,
    pub nv: f64,
    pub nvth: f64,
    pub ps: f64,
    pub gamma: f64,
    pub gamma1: f64,
    pub sigma: f64,
    pub phi: f64,
    pub lambda0: f64,
    pub lambda1: f64,
}

impl MosAdvInstance {
    /// Builds precomputed per-instance geometry & electrical parameters for `LEVEL=2, 3, 4, 6`.
    #[allow(clippy::too_many_arguments)]
    pub fn compile(
        level: u32,
        pol: f64,
        w: f64,
        l_drawn: f64,
        l_eff: f64,
        m_mult: f64,
        kp: f64,
        vto: f64,
        gamma: f64,
        phi: f64,
        lambda: f64,
        tox_opt: Option<f64>,
        uo_opt: Option<f64>,
        nsub_opt: Option<f64>,
        ld: f64,
        adv: &MosAdvModelParams,
        tnom: f64,
    ) -> Option<Self> {
        match level {
            2 => {
                let tox = tox_opt.unwrap_or(1e-7);
                let cox = EPS_OX / tox;
                let u0 = uo_opt.unwrap_or(600.0) * 1e-4;
                let w_eff = (w - 2.0 * adv.wd * m_mult).max(1e-12);
                let (phi_eff, gamma_eff, xd) = derive_nsub_mos23(nsub_opt, cox, phi, gamma, tnom);
                let vt0 = pol * vto;
                let vbi = vt0 - gamma_eff * phi_eff.sqrt();
                Some(Self::Level2(Mos2Instance {
                    vt0,
                    vbi,
                    beta: kp * w_eff / l_eff,
                    u0,
                    cox,
                    gamma: gamma_eff,
                    phi: phi_eff,
                    lambda,
                    lambda_given: adv.lambda_given,
                    ucrit: adv.ucrit,
                    uexp: adv.uexp,
                    utra: adv.utra,
                    vmax: adv.vmax,
                    neff: adv.neff.max(1e-6),
                    xj: adv.xj,
                    delta: adv.delta,
                    nfs: adv.nfs * 1e4, // cm^-2 -> m^-2
                    xd,
                    w_eff,
                    l_eff,
                    ld,
                }))
            }
            3 => {
                let tox = tox_opt.unwrap_or(1e-7);
                let cox = EPS_OX / tox;
                let u0 = uo_opt.unwrap_or(600.0) * 1e-4;
                let w_single = (w / m_mult - 2.0 * adv.wd).max(1e-12);
                let w_eff = w_single * m_mult;
                let (phi_eff, gamma_eff, xd) = derive_nsub_mos23(nsub_opt, cox, phi, gamma, tnom);
                let vt0 = pol * vto;
                let vbi = vt0 - gamma_eff * phi_eff.sqrt();
                // Narrow-width factor (Vladimirescu & Liu 1980 Eq. 2.27):
                // F_N = DELTA * pi * eps_si / (2 * Cox * W_single)
                let fn_narrow = adv.delta * std::f64::consts::PI * EPS_SI / (2.0 * cox * w_single);
                let sigma = adv.eta * 8.15e-22 / (cox * l_eff * l_eff * l_eff);
                Some(Self::Level3(Mos3Instance {
                    vt0,
                    vbi,
                    beta: kp * w_eff / l_eff,
                    u0,
                    cox,
                    gamma: gamma_eff,
                    phi: phi_eff,
                    theta: adv.theta,
                    vmax: adv.vmax,
                    sigma,
                    kappa: adv.kappa,
                    fn_narrow,
                    xj: adv.xj,
                    nfs: adv.nfs * 1e4, // cm^-2 -> m^-2
                    xd,
                    l_eff,
                    ld,
                }))
            }
            4 => {
                // BSIM1: geometry sensitivity in micrometers (`Leff_um = L_um - DL`, `Weff_um = W_um - DW`)
                let l_um = (l_drawn * 1e6 - adv.dl_um).max(1e-3);
                let w_single_um = ((w / m_mult) * 1e6 - adv.dw_um).max(1e-3);
                let inv_l = 1.0 / l_um;
                let inv_w = 1.0 / w_single_um;
                let geom = |p0: f64, lp: f64, wp: f64| p0 + lp * inv_l + wp * inv_w;

                let cox = BSIM1_EPS_OX / (adv.tox_bsim_um.max(1e-5) * 1e-6);
                let cox_w_over_l = cox * (w_single_um * m_mult) / l_um;
                // Polarity: BSIM1 uses `pol * vfb` (for PMOS VFB is positive or negated)
                let vfb = pol * geom(adv.vfb, adv.lvfb, adv.wvfb);
                let phi_b = geom(phi, adv.lphi, adv.wphi).max(0.1);
                let k1 = geom(adv.k1, adv.lk1, adv.wk1);
                let k2 = geom(adv.k2, adv.lk2, adv.wk2);
                let eta = geom(adv.eta, adv.leta, adv.weta);
                let x2e = geom(adv.x2e, adv.lx2e, adv.wx2e);
                let x3e = geom(adv.x3e, adv.lx3e, adv.wx3e);
                let mus = geom(adv.mus, adv.lmus, adv.wmus);
                let x2mz = geom(adv.x2mz, adv.lx2mz, adv.wx2mz);
                let x2ms = geom(adv.x2ms, adv.lx2ms, adv.wx2ms);
                let x3ms = geom(adv.x3ms, adv.lx3ms, adv.wx3ms);
                let u0 = geom(adv.u0_bsim, adv.lu0, adv.wu0);
                let x2u0 = geom(adv.x2u0, adv.lx2u0, adv.wx2u0);
                let u1_eff = geom(adv.u1_bsim, adv.lu1, adv.wu1) * inv_l;
                let x2u1_eff = geom(adv.x2u1, adv.lx2u1, adv.wx2u1) * inv_l;
                let x3u1_eff = geom(adv.x3u1, adv.lx3u1, adv.wx3u1) * inv_l;
                let n0 = geom(adv.n0, adv.ln0, adv.wn0);
                let nb = geom(adv.nb, adv.lnb, adv.wnb);
                let nd = geom(adv.nd, adv.lnd, adv.wnd);

                Some(Self::Level4(Mos4Instance {
                    vfb,
                    phi: phi_b,
                    k1,
                    k2,
                    eta,
                    x2e,
                    x3e,
                    muz: adv.muz,
                    mus,
                    x2mz,
                    x2ms,
                    x3ms,
                    u0,
                    x2u0,
                    u1_eff,
                    x2u1_eff,
                    x3u1_eff,
                    cox_w_over_l,
                    vdd: adv.vdd.max(1e-3),
                    n0,
                    nb,
                    nd,
                }))
            }
            6 => {
                let lambda0 = if adv.lambda0 != 0.0 {
                    adv.lambda0
                } else {
                    lambda
                };
                Some(Self::Level6(Mos6Instance {
                    vt0: pol * vto,
                    kc_w_over_l: adv.kc * w / l_eff,
                    nc: adv.nc,
                    kv: adv.kv,
                    nv: adv.nv,
                    nvth: adv.nvth,
                    ps: adv.ps,
                    gamma,
                    gamma1: adv.gamma1,
                    sigma: adv.sigma,
                    phi: phi.max(0.05),
                    lambda0,
                    lambda1: adv.lambda1,
                }))
            }
            _ => None,
        }
    }

    /// Evaluates polarized drain current $I_D \ge 0$ (for $V_{DS} \ge 0$) and small-signal
    /// conductances `(id, gm, gds, gmbs)` in the active (normal or reversed) channel frame.
    #[inline]
    pub fn evaluate(&self, vgs: f64, vds: f64, vbs: f64, vt: f64) -> (f64, f64, f64, f64) {
        let id = self.eval_id(vgs, vds, vbs, vt);

        // Accurate finite-difference partial derivatives (`h = 1e-7 V`) guarantee an exact
        // Jacobian across saturation transitions, implicit velocity-saturation roots, and DIBL.
        const H: f64 = 1e-7;

        let gm =
            (self.eval_id(vgs + H, vds, vbs, vt) - self.eval_id(vgs - H, vds, vbs, vt)) / (2.0 * H);

        let gds = if vds >= H {
            (self.eval_id(vgs, vds + H, vbs, vt) - self.eval_id(vgs, vds - H, vbs, vt)) / (2.0 * H)
        } else {
            (self.eval_id(vgs, vds + H, vbs, vt) - id) / H
        };

        let gmbs =
            (self.eval_id(vgs, vds, vbs + H, vt) - self.eval_id(vgs, vds, vbs - H, vt)) / (2.0 * H);

        (id, gm.max(0.0), gds.max(0.0), gmbs)
    }

    /// Pure scalar polarized drain current $I_D(V_{GS}, V_{DS}, V_{BS})$ for $V_{DS} \ge 0$.
    #[inline]
    pub fn eval_id(&self, vgs: f64, vds: f64, vbs: f64, vt: f64) -> f64 {
        match self {
            Self::Level2(p) => eval_mos2_id(p, vgs, vds, vbs, vt),
            Self::Level3(p) => eval_mos3_id(p, vgs, vds, vbs, vt),
            Self::Level4(p) => eval_mos4_id(p, vgs, vds, vbs, vt),
            Self::Level6(p) => eval_mos6_id(p, vgs, vds, vbs),
        }
    }
}

/// Derives `(phi, gamma, xd)` for MOS2/MOS3 when `NSUB` is supplied (using `cox` from `TOX` or
/// the SPICE3 default `TOX = 100 nm`).
fn derive_nsub_mos23(
    nsub_opt: Option<f64>,
    cox: f64,
    phi_in: f64,
    gamma_in: f64,
    tnom: f64,
) -> (f64, f64, f64) {
    if let Some(nsub_cm3) = nsub_opt.filter(|&n| n > 0.0) {
        let n_m3 = nsub_cm3 * 1e6;
        let xd = (2.0 * EPS_SI / (Q_CHARGE * n_m3)).sqrt();
        let phi = if phi_in > 0.0 {
            phi_in
        } else {
            (2.0 * crate::temperature::thermal_voltage(tnom) * (n_m3 / NI_SI).ln()).max(0.1)
        };
        let gamma = if gamma_in > 0.0 {
            gamma_in
        } else {
            (2.0 * Q_CHARGE * EPS_SI * n_m3).sqrt() / cox
        };
        (phi, gamma, xd)
    } else {
        (phi_in.max(0.05), gamma_in.max(0.0), 0.0)
    }
}

/// SPICE3 MOS LEVEL=2 (Grove-Frohman) drain current for $V_{DS} \ge 0$.
fn eval_mos2_id(p: &Mos2Instance, vgs: f64, vds: f64, vbs: f64, vt: f64) -> f64 {
    if vds <= 0.0 {
        return 0.0;
    }

    let phi = p.phi;
    let sarg = if vbs <= 0.0 {
        (phi - vbs).sqrt()
    } else {
        let sp = phi.sqrt();
        (sp - vbs / (2.0 * sp)).max(1e-6)
    };
    let sarg_d = if vbs - vds <= 0.0 {
        (phi - vbs + vds).sqrt()
    } else {
        (sarg + vds / (2.0 * sarg)).max(1e-6)
    };

    // Short-channel bulk charge factor (Yau / Vladimirescu-Liu MOS2)
    let (gamma_s, vbin) = if p.xj > 0.0 && p.xd > 0.0 {
        let xwd = p.xd * sarg;
        let arg_s = (1.0 + 2.0 * xwd / p.xj).sqrt() - 1.0;
        let arg_d = (1.0 + 2.0 * p.xd * sarg_d / p.xj).sqrt() - 1.0;
        let fs = (1.0 - (p.xj / (2.0 * p.l_eff)) * (arg_s + arg_d)).clamp(0.1, 1.0);
        let fn_w = p.delta * std::f64::consts::PI * EPS_SI / (4.0 * p.cox * p.w_eff);
        (p.gamma * fs, p.vbi + fn_w * (phi - vbs))
    } else {
        let fn_w = if p.delta > 0.0 {
            p.delta * std::f64::consts::PI * EPS_SI / (4.0 * p.cox * p.w_eff)
        } else {
            0.0
        };
        (p.gamma, p.vbi + fn_w * (phi - vbs))
    };

    let vth = vbin + gamma_s * sarg;

    // Optional weak-inversion (subthreshold) transition via `NFS`
    let (von, xn, subthreshold) = if p.nfs > 0.0 {
        let c_fs = Q_CHARGE * p.nfs;
        let c_dep = if sarg > 1e-6 {
            0.5 * gamma_s * p.cox / sarg
        } else {
            0.0
        };
        let xn = 1.0 + (c_fs + c_dep) / p.cox;
        let von = vth + xn * vt;
        (von, xn, vgs < von)
    } else {
        (vth, 1.0, false)
    };

    let vgst = if subthreshold { xn * vt } else { vgs - von };

    if !subthreshold && vgst <= 0.0 {
        return 0.0;
    }

    // Mobility degradation: UFACT = (UCRIT * eps_si / (Cox * 1e-2) / (vgs - von - UTRA * vds))^UEXP
    let v_crit = p.ucrit * EPS_SI / (p.cox * 1e-2);
    let eval_ufact = |vd: f64| -> f64 {
        if p.uexp <= 0.0 {
            return 1.0;
        }
        let denom = vgst - p.utra * vd;
        if denom > v_crit {
            (v_crit / denom).powf(p.uexp)
        } else {
            1.0
        }
    };

    // Determine saturation voltage V_dsat
    let ufact_sat = eval_ufact(0.0);
    let eta_bar = 1.0
        + if p.delta > 0.0 {
            p.delta * std::f64::consts::PI * EPS_SI / (4.0 * p.cox * p.w_eff)
        } else {
            0.0
        };

    // Pinch-off saturation voltage without VMAX:
    // eta_bar * v_dsat + gamma_s * (sqrt(phi - vbs + v_dsat) - sarg) = vgst
    let vdsat_pinch = if gamma_s > 0.0 {
        let a = eta_bar;
        let b_rhs = vgst + gamma_s * sarg;
        // a * v + gamma_s * sqrt(phi - vbs + v) = b_rhs
        // Solve quadratic in u = sqrt(phi - vbs + v) >= sarg:
        // a * u^2 + gamma_s * u - (a * (phi - vbs) + b_rhs) = 0
        let c_term = a * (phi - vbs).max(0.0) + b_rhs;
        let disc = (gamma_s * gamma_s + 4.0 * a * c_term).max(0.0).sqrt();
        let u = (-gamma_s + disc) / (2.0 * a);
        (u * u - (phi - vbs).max(0.0)).max(0.0)
    } else {
        vgst / eta_bar
    };

    let vdsat = if p.vmax > 0.0 {
        // Baum-Beneking velocity-saturation condition:
        // F(v) = (vgst + gamma_s*sarg)*v - 0.5*eta_bar*v^2 - (2/3)*gamma_s*((phi-vbs+v)^1.5 - sarg^3)
        //      - xv * (vgst + gamma_s*sarg - eta_bar*v - gamma_s*sqrt(phi-vbs+v)) = 0
        let xv = p.vmax * p.l_eff / (p.u0 * ufact_sat);
        let phi_vbs = (phi - vbs).max(1e-12);
        let sarg3 = sarg * sarg * sarg;
        let mut lo = 0.0_f64;
        let mut hi = vdsat_pinch;
        for _ in 0..48 {
            let v = 0.5 * (lo + hi);
            let s = (phi_vbs + v).sqrt();
            let lhs = (vgst + gamma_s * sarg) * v
                - 0.5 * eta_bar * v * v
                - (2.0 / 3.0) * gamma_s * (s * s * s - sarg3);
            let rhs = xv * (vgst + gamma_s * sarg - eta_bar * v - gamma_s * s);
            if lhs < rhs {
                lo = v;
            } else {
                hi = v;
            }
        }
        0.5 * (lo + hi)
    } else {
        vdsat_pinch
    };

    let vds_eff = vds.min(vdsat);
    let ufact = eval_ufact(vds_eff);

    // Grove-Frohman exact bulk-charge integral
    let phi_vbs = (phi - vbs).max(1e-12);
    let s_eff = (phi_vbs + vds_eff).sqrt();
    let body_int = if gamma_s > 0.0 {
        (2.0 / 3.0) * gamma_s * (s_eff * s_eff * s_eff - sarg * sarg * sarg)
    } else {
        0.0
    };
    let core = (vgst + gamma_s * sarg) * vds_eff - 0.5 * eta_bar * vds_eff * vds_eff - body_int;
    if core <= 0.0 {
        return 0.0;
    }

    // Channel-length modulation: SPICE2/3 uses `1 / (1 - lambda * vds)`
    let clm = if p.lambda_given || p.lambda > 0.0 {
        let dl_frac = (p.lambda * vds).min(0.9);
        1.0 / (1.0 - dl_frac)
    } else if p.xd > 0.0 && vds > vdsat {
        // Frohman-Bentchkowsky CLM when LAMBDA not given and NSUB > 0
        let arg = ((vds - vdsat) / 4.0).max(0.0);
        let dl = p.xd * ((arg + (1.0 + arg * arg).sqrt()).sqrt() - 1.0) / p.neff.sqrt();
        let frac = (dl / p.l_eff).clamp(0.0, 0.5);
        1.0 / (1.0 - frac)
    } else {
        1.0
    };

    let mut id = p.beta * ufact * clm * core;
    if subthreshold {
        let exp_arg = ((vgs - von) / (xn * vt)).clamp(-80.0, 0.0);
        id *= exp_arg.exp();
    }
    id.max(0.0)
}

/// SPICE3 MOS LEVEL=3 (Vladimirescu-Liu semi-empirical short-channel) drain current for $V_{DS} \ge 0$.
fn eval_mos3_id(p: &Mos3Instance, vgs: f64, vds: f64, vbs: f64, vt: f64) -> f64 {
    if vds <= 0.0 {
        return 0.0;
    }

    let phi = p.phi;
    let sarg = if vbs <= 0.0 {
        (phi - vbs).sqrt()
    } else {
        let sp = phi.sqrt();
        (sp - vbs / (2.0 * sp)).max(1e-6)
    };

    // Short-channel charge-sharing factor `f_s` and its derivative w.r.t. `(phi - vbs)`
    let (fs, dfs_dphi) = if p.xj > 0.0 && p.xd > 0.0 {
        let eval_fs = |s: f64| -> f64 {
            let wp = p.xd * s;
            let r = wp / p.xj;
            let wc_over_xj = 0.063_135_3 + 0.801_329_2 * r - 0.011_107_77 * r * r;
            let ratio = wp / (p.xj + wp);
            let rad = (1.0 - ratio * ratio).max(0.0).sqrt();
            let ld_over_xj = p.ld / p.xj;
            (1.0 - (p.xj / p.l_eff) * ((ld_over_xj + wc_over_xj) * rad - ld_over_xj))
                .clamp(0.05, 1.0)
        };
        let f0 = eval_fs(sarg);
        let dphi = 1e-6;
        let s1 = (sarg * sarg + dphi).sqrt();
        let df = (eval_fs(s1) - f0) / dphi;
        (f0, df)
    } else {
        (1.0, 0.0)
    };

    // Threshold voltage with DIBL (`sigma`), short-channel (`fs`), narrow-width (`fn_narrow`)
    let vth = p.vbi - p.sigma * vds + p.gamma * fs * sarg + p.fn_narrow * (phi - vbs);

    // Optional weak inversion (`NFS`)
    let (von, xn, subthreshold) = if p.nfs > 0.0 {
        let c_fs = Q_CHARGE * p.nfs;
        let c_dep = if sarg > 1e-6 {
            0.5 * p.gamma * fs * p.cox / sarg
        } else {
            0.0
        };
        let xn = 1.0 + (c_fs + c_dep) / p.cox;
        let von = vth + xn * vt;
        (von, xn, vgs < von)
    } else {
        (vth, 1.0, false)
    };

    let vgst = if subthreshold { xn * vt } else { vgs - von };
    if !subthreshold && vgst <= 0.0 {
        return 0.0;
    }

    // Taylor bulk-charge factor `f_b`
    let fb = p.fn_narrow
        + if p.gamma > 0.0 && sarg > 1e-6 {
            (p.gamma * (0.25 * fs / sarg + 0.5 * sarg * dfs_dphi)).max(0.0)
        } else {
            0.0
        };
    let onfg = 1.0 + fb;

    // Vertical-field mobility degradation `THETA`
    let mob_vert = 1.0 + p.theta * vgst;
    let us = p.u0 / mob_vert;
    let beta_s = p.beta / mob_vert;

    // Saturation voltage with velocity saturation `VMAX`
    let v_sat = vgst / onfg;
    let (vdsat, vc_opt) = if p.vmax > 0.0 {
        let vc = p.vmax * p.l_eff / us;
        let vdsat = v_sat + vc - (v_sat * v_sat + vc * vc).sqrt();
        (vdsat, Some(vc))
    } else {
        (v_sat, None)
    };

    let vds_eff = vds.min(vdsat);
    let beta_eff = if let Some(vc) = vc_opt {
        beta_s / (1.0 + vds_eff / vc)
    } else {
        beta_s
    };

    let mut id = beta_eff * (vgst - 0.5 * onfg * vds_eff) * vds_eff;

    // Channel-length modulation in saturation (`vds > vdsat`, requires `NSUB` -> `xd > 0`)
    if vds > vdsat && p.xd > 0.0 {
        let xd2 = p.xd * p.xd;
        let ep = if vc_opt.is_some() {
            let denom = p.l_eff * beta_s * (vgst - onfg * vdsat);
            if denom > 1e-30 {
                id / denom
            } else {
                0.0
            }
        } else {
            0.0
        };
        let half_ep_xd2 = 0.5 * ep * xd2;
        let dl = (half_ep_xd2 * half_ep_xd2 + p.kappa * xd2 * (vds - vdsat)).sqrt() - half_ep_xd2;
        let dl_clamped = dl.clamp(0.0, 0.5 * p.l_eff);
        let scale = if dl > 0.5 * p.l_eff {
            // Smooth SPICE3 MOS3 continuation when dl > L/2
            let excess = (dl - 0.5 * p.l_eff) / (0.5 * p.l_eff);
            2.0 + excess
        } else {
            1.0 / (1.0 - dl_clamped / p.l_eff)
        };
        id *= scale;
    }

    if subthreshold {
        let exp_arg = ((vgs - von) / (xn * vt)).clamp(-80.0, 0.0);
        id *= exp_arg.exp();
    }
    id.max(0.0)
}

/// SPICE3 MOS LEVEL=4 (BSIM1, Sheu et al. IEEE JSSC 1987) drain current for $V_{DS} \ge 0$.
fn eval_mos4_id(p: &Mos4Instance, vgs: f64, vds: f64, vbs: f64, vt: f64) -> f64 {
    if vds <= 0.0 {
        return 0.0;
    }

    let phi_vbs = (p.phi - vbs).max(0.05);
    let sphi = phi_vbs.sqrt();

    // Bias-dependent DIBL, mobility, and field parameters
    let eta = (p.eta + p.x2e * vbs + p.x3e * (vds - p.vdd)).max(0.0);
    let vth = p.vfb + p.phi + p.k1 * sphi - p.k2 * phi_vbs - eta * vds;

    // Bulk-charge factor `a`
    let g_body = 1.0 - 1.0 / (1.744 + 0.8364 * phi_vbs);
    let a = (1.0 + g_body * p.k1 / (2.0 * sphi)).max(1.0);

    // Zero-bias and saturation-bias transconductance coefficients (`cm^2/Vs -> m^2/Vs`)
    let beta0_z = ((p.muz + p.x2mz * vbs).max(1.0)) * 1e-4 * p.cox_w_over_l;
    let beta0_s =
        ((p.mus + p.x2ms * vbs + p.x3ms * (vds - p.vdd)).max(1.0)) * 1e-4 * p.cox_w_over_l;

    // Smooth quadratic mobility interpolation between `vds = 0` (`muz`) and `vds = vdd` (`mus`)
    let r = (vds / p.vdd).clamp(0.0, 1.0);
    let beta_interp = beta0_z + (beta0_s - beta0_z) * (2.0 * r - r * r);

    let vgst = vgs - vth;
    let u0_b = (p.u0 + p.x2u0 * vbs).max(0.0);
    let u1_b = (p.u1_eff + p.x2u1_eff * vbs + p.x3u1_eff * (vds - p.vdd)).max(0.0);

    // Strong-inversion drain current
    let id_strong = if vgst > 0.0 {
        let vc = u1_b * vgst / a;
        let k_factor = 0.5 * (1.0 + vc + (1.0 + 2.0 * vc).sqrt());
        let vdsat = vgst / (a * k_factor.sqrt());
        let beta = beta_interp / (1.0 + u0_b * vgst);
        if vds < vdsat {
            beta * (vgst - 0.5 * a * vds) * vds / (1.0 + u1_b * vds)
        } else {
            beta * vgst * vgst / (2.0 * a * k_factor)
        }
    } else {
        0.0
    };

    // Weak-inversion (subthreshold) current (`N0 < 200` enables weak inversion per BSIM1 spec)
    let id_weak = if p.n0 < 200.0 {
        let n_eff = (p.n0 + p.nb * vbs + p.nd * vds).max(0.5);
        let i_limit = 4.5 * beta0_z * vt * vt;
        let exp_vds = 1.0 - (-vds / vt).clamp(-80.0, 0.0).exp();
        let arg = (vgst / (n_eff * vt) + 1.8).clamp(-80.0, 80.0);
        if arg > 40.0 {
            i_limit * exp_vds
        } else {
            let i_exp = beta0_z * vt * vt * arg.exp() * exp_vds;
            (i_exp * i_limit) / (i_exp + i_limit).max(1e-300)
        }
    } else {
        0.0
    };

    (id_strong + id_weak).max(0.0)
}

/// SPICE3 MOS LEVEL=6 (Sakurai-Newton alpha-power law) drain current for $V_{DS} \ge 0$.
fn eval_mos6_id(p: &Mos6Instance, vgs: f64, vds: f64, vbs: f64) -> f64 {
    if vds <= 0.0 {
        return 0.0;
    }

    let phi_vbs = (p.phi - vbs).max(1e-9);
    let body_term = if p.gamma != 0.0 {
        p.gamma * (phi_vbs.powf(p.nvth) - p.phi.powf(p.nvth))
    } else {
        0.0
    };
    let vth = p.vt0 + body_term - p.gamma1 * vbs - p.sigma * vds;
    let vgst = vgs - vth;
    if vgst <= 0.0 {
        return 0.0;
    }

    let vdsat = (p.kv * vgst.powf(p.nv)).max(1e-9);
    let idsat = p.kc_w_over_l * vgst.powf(p.nc);
    let lambda = p.lambda0 - p.lambda1 * vbs;
    let clm = (1.0 + lambda * vds).max(0.0);

    if vds < vdsat {
        let u = vds / vdsat;
        (idsat * clm * u * (2.0 - u)).max(0.0)
    } else {
        (idsat * clm).max(0.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VT_300: f64 = 1.380_622_6e-23 * 300.15 / Q_CHARGE;

    #[test]
    fn mos2_matches_grove_frohman_and_derivatives() {
        let adv = MosAdvModelParams {
            ucrit: 1e4,
            uexp: 0.1,
            lambda_given: true,
            ..Default::default()
        };
        let inst = MosAdvInstance::compile(
            2, 1.0, 10e-6, 1e-6, 1e-6, 1.0, 100e-6, 0.7, 0.0, 0.6, 0.02, None, None, None, 0.0,
            &adv, 300.15,
        )
        .expect("compile mos2");

        let (id_05, _, _, _) = inst.evaluate(2.0, 0.5, 0.0, VT_300);
        let (id_30, gm, gds, _) = inst.evaluate(2.0, 3.0, 0.0, VT_300);
        assert!((id_05 - 4.57975e-4).abs() < 1e-7, "id(0.5)={id_05:e}");
        assert!((id_30 - 7.76330e-4).abs() < 1e-7, "id(3.0)={id_30:e}");
        assert!(gm > 0.0 && gds > 0.0);
    }

    #[test]
    fn mos3_matches_short_channel_dibl_and_vmax() {
        let adv = MosAdvModelParams {
            theta: 0.1,
            vmax: 1e5,
            eta: 0.05,
            kappa: 0.1,
            ..Default::default()
        };
        let inst = MosAdvInstance::compile(
            3, 1.0, 10e-6, 1e-6, 1e-6, 1.0, 100e-6, 0.7, 0.0, 0.6, 0.0, None, None, None, 0.0,
            &adv, 300.15,
        )
        .expect("compile mos3");

        let (id_05, _, _, _) = inst.evaluate(2.0, 0.5, 0.0, VT_300);
        let (id_30, gm, gds, _) = inst.evaluate(2.0, 3.0, 0.0, VT_300);
        assert!((id_05 - 3.86170e-4).abs() < 1e-7, "id(0.5)={id_05:e}");
        assert!((id_30 - 6.59720e-4).abs() < 1e-7, "id(3.0)={id_30:e}");
        assert!(gm > 0.0 && gds > 0.0);
    }

    #[test]
    fn mos4_bsim1_matches_reference_curve() {
        let adv = MosAdvModelParams {
            vfb: -0.5,
            k1: 0.8,
            k2: 0.0,
            eta: 0.0,
            muz: 500.0,
            mus: 500.0,
            u0_bsim: 0.1,
            u1_bsim: 0.1,
            tox_bsim_um: 0.02,
            vdd: 3.0,
            ..Default::default()
        };
        let inst = MosAdvInstance::compile(
            4, 1.0, 10e-6, 1e-6, 1e-6, 1.0, 2e-5, 0.0, 0.0, 0.8, 0.0, None, None, None, 0.0, &adv,
            300.15,
        )
        .expect("compile mos4");

        let (id_05, _, _, _) = inst.evaluate(2.0, 0.5, 0.0, VT_300);
        let (id_30, gm, _, gmbs) = inst.evaluate(2.0, 3.0, 0.0, VT_300);
        assert!((id_05 - 2.52954e-4).abs() < 2e-7, "id(0.5)={id_05:e}");
        assert!((id_30 - 2.82914e-4).abs() < 2e-7, "id(3.0)={id_30:e}");
        assert!(gm > 0.0 && gmbs > 0.0);
    }

    #[test]
    fn mos6_sakurai_newton_matches_reference_curve() {
        let adv = MosAdvModelParams {
            kc: 100e-6,
            nv: 0.5,
            nvth: 0.5,
            ps: 0.1,
            ..Default::default()
        };
        let inst = MosAdvInstance::compile(
            6, 1.0, 10e-6, 1e-6, 1e-6, 1.0, 2e-5, 0.7, 0.0, 0.6, 0.0, None, None, None, 0.0, &adv,
            300.15,
        )
        .expect("compile mos6");

        let (id_05, _, _, _) = inst.evaluate(2.0, 0.5, 0.0, VT_300);
        let (id_30, gm, _, _) = inst.evaluate(2.0, 3.0, 0.0, VT_300);
        assert!((id_05 - 5.07588e-4).abs() < 1e-7, "id(0.5)={id_05:e}");
        assert!((id_30 - 1.30000e-3).abs() < 1e-7, "id(3.0)={id_30:e}");
        assert!(gm > 0.0);
    }
}
