// SPDX-License-Identifier: Apache-2.0
//! File and CLI integration for large-signal RF analyses.
#![deny(unsafe_code)]
use super::*;
use rustspice_solver::hb::Spectrum;

#[derive(Debug, clap::Args)]
pub struct Options {
    /// Write rustspice.hb.v1 harmonic balance phasors and power metrics.
    #[arg(long)]
    pub hb_json: Option<PathBuf>,
    /// Embed reverse-mode metric derivatives in the HB spectrum.
    #[arg(long)]
    pub hb_adjoint: bool,
    /// Write a standalone rustspice.hb-adjoint.v1 document.
    #[arg(long)]
    pub hb_adjoint_json: Option<PathBuf>,
    /// Select comma-separated HB scalar metrics (default all applicable).
    #[arg(long, value_delimiter = ',')]
    pub hb_adjoint_metrics: Vec<String>,
    /// Additional per-instance absolute peaks DEV.vce, DEV.vbe or DEV.vds.
    #[arg(long, value_delimiter = ',')]
    pub hb_adjoint_peak: Vec<String>,
    /// Circuit sensitivities for --sp-adjoint and --hb-adjoint (DEV.PARAM).
    #[arg(long, value_delimiter = ',')]
    pub adjoint_params: Vec<String>,
    /// Include non-deterministic elapsed time in HB adjoint JSON.
    #[arg(long)]
    pub adjoint_timing: bool,
    /// Write rustspice.pss.v1 shooting spectrum and power metrics.
    #[arg(long)]
    pub pss_json: Option<PathBuf>,
    /// Write rusteda.rf-sweep.v1 parameter, source- or load-pull data.
    #[arg(long)]
    pub sweep_json: Option<PathBuf>,
    /// Use matrix-free GMRES above this real HB dimension (0 forces it).
    #[arg(long, default_value_t = 2000)]
    pub hb_gmres_threshold: usize,
    /// Custom model operating limits in TOML.
    #[arg(long)]
    pub soa: Option<PathBuf>,
    /// Built-in operating limits (ihp-sg13g2).
    #[arg(long)]
    pub soa_pdk: Option<String>,
    /// Exit unsuccessfully on error-level operating limit excursions.
    #[arg(long)]
    pub strict_soa: bool,
}

pub type Error = Box<dyn std::error::Error>;
pub fn write(path: Option<&PathBuf>, data: &impl serde::Serialize) -> Result<(), Error> {
    if let Some(path) = path {
        fs::write(path, serde_json::to_string_pretty(data)?)?;
    }
    Ok(())
}
pub fn waveform(sim: &Simulator, out: &mut raw_out::RawOut, axis: &[f64], rows: &[Vec<f64>]) {
    let (labels, cols) = mna_labels(sim);
    let mut vars = vec![bench::rawfile::Var {
        name: "time".into(),
        kind: "time".into(),
    }];
    vars.extend(raw_vars(&labels));
    let visible = rows
        .iter()
        .map(|r| cols.iter().map(|&i| r[i]).collect())
        .collect::<Vec<_>>();
    out.write_plot(
        &sim.netlist.title,
        "Transient Analysis",
        &vars,
        Some(axis),
        &visible,
    );
}
pub fn report(s: &Spectrum, quiet: bool) -> Result<(), Error> {
    if !quiet {
        println!(
            "[{}] {} iterations, max residual {:.4e}, {}",
            s.solver_mode,
            s.iterations,
            s.residual_norm,
            serde_json::to_string(&s.summary)?
        );
    }
    Ok(())
}

use rustspice_core::watchdog::{self, Limits};
impl Options {
    pub fn rules(&self) -> Result<Option<Limits>, Error> {
        let mut rules = self.soa_pdk.as_deref().map(Limits::preset).transpose()?;
        if let Some(path) = &self.soa {
            rules
                .get_or_insert_with(Default::default)
                .overlay(Limits::from_toml(&fs::read_to_string(path)?)?)
        }
        if self.strict_soa && rules.is_none() {
            return Err("--strict-soa requires --soa or --soa-pdk".into());
        }
        Ok(rules)
    }
}
pub fn check_spectrum(
    sim: &Simulator,
    data: &mut Spectrum,
    limits: Option<&Limits>,
    stats: &mut RunStats,
) -> Result<(), Error> {
    if let Some(limits) = limits {
        let mut axis = data.times.clone();
        if data.schema == "rustspice.hb.v1" {
            for t in &mut axis {
                *t = (*t * data.tones_hz[0] * 360.) % 360.;
            }
        }
        data.soa_violations = limits.inspect(
            &sim.netlist,
            sim.backend.as_ref(),
            &sim.topology.soa,
            &data.samples,
            &axis,
        )?;
        stats
            .soa_violations
            .extend(data.soa_violations.iter().cloned());
    }
    if let Some(dt) = data.summary.max_dt_k {
        stats.max_dt_k = Some(stats.max_dt_k.map_or(dt, |x| x.max(dt)))
    }
    Ok(())
}
pub fn inspect(
    sim: &Simulator,
    limits: &Limits,
    stats: &mut RunStats,
    rows: &[Vec<f64>],
    axis: &[f64],
) -> Result<(), Error> {
    let s = &sim.topology.soa;
    stats.soa_violations.extend(limits.inspect(
        &sim.netlist,
        sim.backend.as_ref(),
        s,
        rows,
        axis,
    )?);
    if let Some(dt) = watchdog::max_dt(s, rows) {
        stats.max_dt_k = Some(stats.max_dt_k.map_or(dt, |x| x.max(dt)))
    }
    Ok(())
}
