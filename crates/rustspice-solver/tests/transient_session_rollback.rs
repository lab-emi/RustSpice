// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Phase 3B verification gates for [`TransientSession`] and OSDI tentative-step rollback.

use std::path::PathBuf;

use rustc_hash::FxHashMap;
use rustspice_backend_cpu::CpuSimdBackend;
use rustspice_core::{compile_netlist, parse_netlist, SimResult};
use rustspice_solver::{
    AdaptiveSparseSolver, IntegrationMethod, NonlinearSolver, NrOptions, TranOptions, TranSink,
    TranSpec, TransientSession, TransientSolver,
};

struct RecordingSink {
    rows: Vec<(f64, Vec<f64>)>,
}

impl RecordingSink {
    fn new() -> Self {
        Self { rows: Vec::new() }
    }
}

impl TranSink for RecordingSink {
    fn row(&mut self, t: f64, x: &[f64]) -> SimResult<()> {
        self.rows.push((t, x.to_vec()));
        Ok(())
    }
}

fn repo_root() -> PathBuf {
    // modules/RustSpice/crates/rustspice-solver -> superproject root
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../..")
        .canonicalize()
        .expect("resolve superproject root")
}

#[test]
fn session_matches_standalone_rc_and_diode_transients() {
    let decks = [
        (
            "linear_rc",
            r#"
* Linear RC step response
V1 in 0 PULSE(0 1.2 1n 0.2n 0.2n 10n 20n)
R1 in out 1k
C1 out 0 1p
.end
"#,
            TranSpec::new(0.25e-9, 12e-9),
        ),
        (
            "nonlinear_diode",
            r#"
* Nonlinear diode half-wave clamp
V1 in 0 SIN(0 2.0 50meg)
R1 in mid 500
D1 mid out DMOD
R2 out 0 2k
C1 out 0 2p
.model DMOD D(IS=1e-14 N=1.05 CJO=50f)
.end
"#,
            TranSpec::new(0.5e-9, 20e-9),
        ),
    ];

    let backend = CpuSimdBackend::new();
    let ic = FxHashMap::default();

    for (label, deck, spec) in decks {
        let netlist = parse_netlist(deck).expect("parse deck");

        // Reference standalone run
        let mut topo_ref = compile_netlist(&netlist).expect("compile ref");
        let mut lin_ref = AdaptiveSparseSolver::compile(&topo_ref.jacobian).expect("lin ref");
        let mut nr_ref = NonlinearSolver::new(topo_ref.soa.mna_dim, NrOptions::default());
        let mut tr_ref = TransientSolver::new(TranOptions::default());
        let ref_res = tr_ref
            .solve_transient_spec(
                &mut topo_ref,
                &backend,
                &mut lin_ref,
                &mut nr_ref,
                &spec,
                &ic,
            )
            .expect("standalone transient");

        // Persistent session stepping barrier-by-barrier
        let mut topo_ses = compile_netlist(&netlist).expect("compile ses");
        let mut lin_ses = AdaptiveSparseSolver::compile(&topo_ses.jacobian).expect("lin ses");
        let mut nr_ses = NonlinearSolver::new(topo_ses.soa.mna_dim, NrOptions::default());
        let mut tr_ses = TransientSolver::new(TranOptions::default());
        let mut sink = RecordingSink::new();
        {
            let mut session = TransientSession::new(
                &mut tr_ses,
                &mut topo_ses,
                &backend,
                &mut lin_ses,
                &mut nr_ses,
                &spec,
                &ic,
                Some(&mut sink),
            )
            .expect("create session");
            while session.time_s() < spec.tstop - 1e-18 {
                let _trial = session.propose_step(spec.tstop).expect("propose step");
                session.accept_trial().expect("accept trial");
            }
            let stats = session.finish().expect("finish session");
            assert_eq!(stats.rows, sink.rows.len(), "{label}: row count mismatch");
        }

        assert_eq!(
            sink.rows.len(),
            ref_res.time_points.len(),
            "{label}: output row count diverged"
        );
        let mut max_err = 0.0_f64;
        for (i, ((ts, xs), (&tr, xr))) in sink
            .rows
            .iter()
            .zip(ref_res.time_points.iter().zip(ref_res.waveforms.iter()))
            .enumerate()
        {
            assert!(
                (ts - tr).abs() <= 1e-18,
                "{label} row {i}: time mismatch {ts} vs {tr}"
            );
            for (k, (&vs, &vr)) in xs.iter().zip(xr.iter()).enumerate() {
                max_err = max_err.max((vs - vr).abs());
                assert!(
                    (vs - vr).abs() <= 1e-12,
                    "{label} row {i} unknown {k}: {vs} vs {vr}"
                );
            }
        }
        assert!(max_err <= 1e-12, "{label}: max_err={max_err:e}");
    }
}

#[test]
fn session_dynamic_bridge_conductance_invalidates_lu_and_defers_sink() {
    // Rail-referenced D2A bridge resistor pair driving an RC load (`out`).
    let deck = r#"
* Dynamic rail-referenced D2A bridge test
Vdd vdd 0 1.2
Vss vss 0 0.0
R__d2a_hi out vdd 1e9
R__d2a_lo out vss 100
C_load out 0 1p
.end
"#;
    let netlist = parse_netlist(deck).expect("parse deck");
    let mut topo = compile_netlist(&netlist).expect("compile");
    let backend = CpuSimdBackend::new();
    let mut lin = AdaptiveSparseSolver::compile(&topo.jacobian).expect("lin");
    let mut nr = NonlinearSolver::new(topo.soa.mna_dim, NrOptions::default());
    let mut tr = TransientSolver::new(TranOptions {
        method: IntegrationMethod::Trapezoidal,
        reltol: 1e-5,
        vntol: 1e-8,
        ..TranOptions::default()
    });
    let spec = TranSpec {
        tstep: 0.1e-9,
        tstop: 2.0e-9,
        tstart: 0.0,
        tmax: Some(0.05e-9),
        uic: false,
    };
    let ic = FxHashMap::default();
    let mut sink = RecordingSink::new();

    {
        let mut session = TransientSession::new(
            &mut tr,
            &mut topo,
            &backend,
            &mut lin,
            &mut nr,
            &spec,
            &ic,
            Some(&mut sink),
        )
        .expect("create session");

        let n_out = session.bind_node("out").expect("bind out");
        let r_hi = session.bind_resistor("R__d2a_hi").expect("bind hi");
        let r_lo = session.bind_resistor("R__d2a_lo").expect("bind lo");

        // Starts near 0 V (driven low by R_lo = 100 ohm, R_hi = 1 Gohm)
        assert!(session.sample_accepted(n_out).abs() < 1e-6);

        // Advance to t = 0.5 ns while low
        while session.time_s() < 0.5e-9 - 1e-18 {
            session.propose_step(0.5e-9).expect("step low");
            session.accept_trial().expect("accept low");
        }
        assert!(session.sample_accepted(n_out).abs() < 1e-6);

        // Flip D2A driver HIGH at t = 0.5 ns (R_hi = 100 ohm, R_lo = 1 Gohm)
        session
            .set_bridge_conductance(r_hi, 1.0 / 100.0)
            .expect("set hi on");
        session
            .set_bridge_conductance(r_lo, 1e-9)
            .expect("set lo off");
        session
            .notify_external_breakpoint(true, Some(1.5e-9))
            .expect("notify bp");

        // Verify rejected trials emit ZERO rows to TranSink
        let rows_before_reject = session.stats().rows;
        let trial_overshoot = session.step_to_exact(1.2e-9).expect("trial overshoot");
        assert!(trial_overshoot.t_next_s > 1.19e-9);
        assert!(session.sample_trial(n_out).expect("trial sample") > 1.0);
        assert_eq!(
            session.stats().rows,
            rows_before_reject,
            "pending trial must not emit rows before accept_trial"
        );
        session.reject_trial();
        assert_eq!(
            session.stats().rows,
            rows_before_reject,
            "rejected trial must emit zero rows"
        );
        assert!((session.time_s() - 0.5e-9).abs() < 1e-18);

        // Now integrate cleanly to t = 1.5 ns (10 time constants of 100 ohm * 1 pF = 0.1 ns)
        while session.time_s() < 1.5e-9 - 1e-18 {
            session.propose_step(1.5e-9).expect("step high");
            session.accept_trial().expect("accept high");
        }
        let v_high = session.sample_accepted(n_out);
        let expected_high = 1.2 * (1.0 - (-10.0_f64).exp());
        assert!(
            (v_high - expected_high).abs() < 2e-3,
            "expected ~{expected_high:.6} V after dynamic R flip, got {v_high:.6} V"
        );

        // Switch to 50/50 divider (R_hi = R_lo = 200 ohm) at t = 1.5 ns -> settles to 0.6 V
        session
            .set_bridge_conductance(r_hi, 1.0 / 200.0)
            .expect("set hi mid");
        session
            .set_bridge_conductance(r_lo, 1.0 / 200.0)
            .expect("set lo mid");
        session
            .notify_external_breakpoint(true, Some(0.5e-9))
            .expect("notify bp mid");
        while session.time_s() < 2.0e-9 - 1e-18 {
            session.propose_step(2.0e-9).expect("step mid");
            session.accept_trial().expect("accept mid");
        }
        let v_mid = session.sample_accepted(n_out);
        assert!(
            (v_mid - 0.6).abs() < 5e-3,
            "expected ~0.6 V midpoint divider, got {v_mid:.6} V"
        );

        let stats = session.finish().expect("finish");
        assert_eq!(stats.rows, sink.rows.len());
    }

    assert!(sink.rows.len() >= 20);
}

#[test]
fn session_osdi_psp103_tentative_step_rollback_matches_direct_integration() {
    let osdi_dir = repo_root().join(".work/osdi");
    let cases = ["psp103.osdi", "psp103_nqs.osdi"];

    for filename in cases {
        let osdi_path = osdi_dir.join(filename);
        assert!(
            osdi_path.is_file(),
            "expected staged OSDI binary at {}",
            osdi_path.display()
        );
        let lib = rustspice_core::OsdiLoadedLibrary::load(&osdi_path).expect("load OSDI");
        let module_name = lib.descriptors()[0].name.clone();

        // Real PSP103/PSP103-NQS CMOS inverter driven by a fast rising edge across switching.
        let deck = format!(
            r#"
* {filename} OSDI CMOS Inverter Rollback Proof
.osdi "{osdi}"
.model nmos_psp {module_name} (type=1 vfb=-0.55 toxo=2.5e-9)
.model pmos_psp {module_name} (type=-1 vfb=0.55 toxo=2.5e-9)
Vdd vdd 0 1.2
Vin in 0 PULSE(0 1.2 0.2n 0.4n 0.4n 2n 4n)
Np1 out in vdd vdd pmos_psp w=2u l=0.13u
Nn1 out in 0 0 nmos_psp w=1u l=0.13u
Cload out 0 20f
.end
"#,
            osdi = osdi_path.display()
        );

        let netlist = parse_netlist(&deck).expect("parse PSP103 deck");
        let backend = CpuSimdBackend::new();
        let ic = FxHashMap::default();
        let spec = TranSpec {
            tstep: 0.05e-9,
            tstop: 1.5e-9,
            tstart: 0.0,
            tmax: Some(0.05e-9),
            uic: false,
        };

        // Sequence of committed target timestamps spanning t = 0..1.2 ns across the switching edge.
        let dt = 0.03e-9;
        let targets: Vec<f64> = (1..=40).map(|k| (k as f64) * dt).collect();

        // Run A: Direct integration directly to every target timestamp with zero rollbacks.
        let mut topo_a = compile_netlist(&netlist).expect("compile A");
        let mut lin_a = AdaptiveSparseSolver::compile(&topo_a.jacobian).expect("lin A");
        let mut nr_a = NonlinearSolver::new(topo_a.soa.mna_dim, NrOptions::default());
        let mut tr_a = TransientSolver::new(TranOptions::default());
        let mut sink_a = RecordingSink::new();
        let mut direct_states: Vec<Vec<f64>> = Vec::with_capacity(targets.len());
        let out_idx;
        {
            let mut session = TransientSession::new(
                &mut tr_a,
                &mut topo_a,
                &backend,
                &mut lin_a,
                &mut nr_a,
                &spec,
                &ic,
                Some(&mut sink_a),
            )
            .expect("session A");
            out_idx = session.bind_node("out").expect("bind out").0;
            for &target in &targets {
                session.step_to_exact(target).expect("direct step");
                session.accept_trial().expect("direct accept");
                direct_states.push(session.accepted_solution().to_vec());
            }
            session.finish().expect("finish A");
        }

        // Sanity check: inverter actually switched across the window.
        let v_start = direct_states.first().unwrap()[out_idx - 1];
        let v_end = direct_states.last().unwrap()[out_idx - 1];
        assert!(
            (v_start - v_end).abs() > 0.8,
            "{filename}: expected full inverter swing (>0.8 V), got v_start={v_start:.4} V -> v_end={v_end:.4} V"
        );

        // Run B: Before EVERY committed target, solve 3 aggressive overshooting tentative steps
        // and reject each via `reject_trial()` (simulating A2D crossing bisection retries!).
        let mut topo_b = compile_netlist(&netlist).expect("compile B");
        let mut lin_b = AdaptiveSparseSolver::compile(&topo_b.jacobian).expect("lin B");
        let mut nr_b = NonlinearSolver::new(topo_b.soa.mna_dim, NrOptions::default());
        let mut tr_b = TransientSolver::new(TranOptions::default());
        let mut sink_b = RecordingSink::new();
        let mut rollback_states: Vec<Vec<f64>> = Vec::with_capacity(targets.len());
        {
            let mut session = TransientSession::new(
                &mut tr_b,
                &mut topo_b,
                &backend,
                &mut lin_b,
                &mut nr_b,
                &spec,
                &ic,
                Some(&mut sink_b),
            )
            .expect("session B");
            for &target in &targets {
                let t_now = session.time_s();
                for mult in [8.0, 3.0, 1.5] {
                    let probe_t = (t_now + mult * dt).min(spec.tstop);
                    if probe_t > t_now + 1e-18 {
                        let _ = session.step_to_exact(probe_t);
                        session.reject_trial();
                    }
                }
                session
                    .step_to_exact(target)
                    .expect("post-rollback exact step");
                session.accept_trial().expect("post-rollback accept");
                rollback_states.push(session.accepted_solution().to_vec());
            }
            let stats = session.finish().expect("finish B");
            assert!(
                stats.rejected_steps >= 100,
                "{filename}: expected >=100 rejected tentative steps, got {}",
                stats.rejected_steps
            );
        }

        assert_eq!(
            sink_a.rows.len(),
            sink_b.rows.len(),
            "{filename}: TranSink row count must match after rollbacks"
        );
        let mut max_diff = 0.0_f64;
        for (step_idx, (sa, sb)) in direct_states.iter().zip(rollback_states.iter()).enumerate() {
            for (k, (&va, &vb)) in sa.iter().zip(sb.iter()).enumerate() {
                let d = (va - vb).abs();
                max_diff = max_diff.max(d);
                assert!(
                    d <= 1e-12,
                    "{filename}: OSDI rollback diverged at step {step_idx} unknown {k}: direct={va:.15e} vs rollback={vb:.15e} (diff={d:.3e})"
                );
            }
        }
        assert!(
            max_diff <= 1e-12,
            "{filename}: OSDI rollback parity exceeded 1e-12 V: max_diff={max_diff:.3e}"
        );
    }
}
