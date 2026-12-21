// SPDX-License-Identifier: Apache-2.0
#![deny(unsafe_code)]

//! RF ports, transmission lines and hierarchical passive device regression tests.

use rustspice_core::{parse_netlist, AcSweepType::Lin, SimError};
use rustspice_solver::{Simulator, SpResult};
use std::f64::consts::PI;

fn sp(body: &str, f: f64) -> SpResult {
    Simulator::from_spice(&format!("RF test\n{body}\n.end\n"))
        .unwrap()
        .run_sp(Lin, 1, f, f, false, false)
        .unwrap()
}

fn close(got: (f64, f64), want: (f64, f64)) {
    assert!(
        (got.0 - want.0).hypot(got.1 - want.1) <= 1e-12,
        "{got:?} != {want:?}"
    );
}

#[test]
fn kurokawa_waves_use_the_entire_impedance_token() {
    for z in [
        "20+j15",
        "20+15j",
        "(20,15)",
        "(20, 15)",
        "20e0+j15e0",
        "0.02k+15j",
        "20+15000mj",
    ] {
        let res = sp(&format!("P1 in 0 portnum=1 z0={z}\nR1 in 0 50"), 1e9);
        assert_eq!(res.z0_ohm, [20.0]);
        assert_eq!(res.z0_imag_ohm, [15.0]);
        close(res.s_matrices[0][0], (2325.0 / 5125.0, 600.0 / 5125.0));
    }
    for z in ["20-j15", "20-15j", "(20,-15)"] {
        let res = sp(&format!("P1 in 0 z0={z}\nR1 in 0 50"), 1e9);
        close(res.s_matrices[0][0], (2325.0 / 5125.0, -600.0 / 5125.0));
    }
    for bad in [
        "0",
        "-1",
        "1e999",
        "20+j",
        "20+15",
        "(20,3,4)",
        "(20 3)",
        "(20,1 5)",
        "20++15j",
        "20+j-2",
        "20+15jj",
        "20junk",
        "20+12jextra",
        "20 3",
    ] {
        assert!(
            matches!(
                parse_netlist(&format!("RF test\nP1 a 0 z0={bad}\n.end")),
                Err(SimError::ParseError { .. })
            ),
            "accepted {bad}"
        );
    }
    let real = sp("P1 a 0 z0=50\nR1 a 0 50", 1e9);
    assert!(real.z0_imag_ohm.is_empty() && real.mixed_mode.is_none());
}

#[test]
fn matched_delay_quarter_wave_transformer_and_stubs() {
    let line = "P1 a 0 z0=50\nT1 a 0 b 0 z0=50 td=10p";
    let thru = sp(&format!("{line}\nP2 b 0 z0=50"), 1e10);
    let theta = 2.0 * PI * 1e10 * 10e-12;
    close(thru.s_matrices[0][0], (0.0, 0.0));
    close(thru.s_matrices[0][2], (theta.cos(), -theta.sin()));
    let quarter = sp(&format!("{line}\nRload b 0 100"), 25e9);
    close(quarter.s_matrices[0][0], ((25.0 - 50.0) / 75.0, 0.0));
    close(
        sp(line, 1e10).s_matrices[0][0],
        ((2.0 * theta).cos(), -(2.0 * theta).sin()),
    );
    let short = sp("P1 a 0 z0=50\nT1 a 0 0 0 z0=50 td=10p", 1e10);
    close(
        short.s_matrices[0][0],
        (-(2.0 * theta).cos(), (2.0 * theta).sin()),
    );
}

#[test]
fn lossy_line_matches_closed_form_abcd() {
    let res = sp(
        "P1 a 0 z0=50\nP2 b 0 z0=50\nO1 a 0 b 0 cable\n.model cable LTRA(R=2 L=250n G=1m C=100p LEN=0.02)",
        1e9,
    );
    // A=D=cosh(sqrt(ZY)*len), B=sqrt(Z/Y)*sinh(...), C=B*Y/Z.
    // S11=(B/50-50*C)/(2*A+B/50+50*C), S21=2/(2*A+B/50+50*C).
    close(
        res.s_matrices[0][0],
        (-7.562523747965607e-5, 5.49225791988052e-5),
    );
    close(
        res.s_matrices[0][2],
        (0.8082892090331545, -0.5872564876780874),
    );
}

#[test]
fn mixed_mode_balanced_one_to_one_through() {
    let mut res = sp(
        "P1 a 0\nP2 b 0\nP3 c 0\nP4 d 0\nT1 a 0 c 0 z0=50 td=10p\nT2 b 0 d 0 z0=50 td=10p",
        25e9,
    );
    assert!(res.set_diff_pairs(&[(1, 2), (2, 3)]).is_err());
    res.set_diff_pairs(&[(1, 2), (3, 4)]).unwrap();
    let m = res.mixed_mode.unwrap();
    close(m.sdd[0][2], (0.0, -1.0));
    close(m.scc[0][2], (0.0, -1.0));
    close(m.sdc[0][2], (0.0, 0.0));
    close(m.scd[0][2], (0.0, 0.0));
}

#[test]
fn touchstone_requires_explicit_dc_only_transient_opt_in() {
    let file = std::env::temp_dir().join(format!("rustspice-tran-{}.s1p", std::process::id()));
    std::fs::write(&file, "# GHz S RI R 50\n1 0 0\n2 0.1 0\n").unwrap();
    let mut sim = Simulator::from_spice(&format!(
        "Y test\nP1 in 0\nYtest in file=\"{}\"\n.end",
        file.display()
    ))
    .unwrap();
    std::fs::remove_file(file).unwrap();
    sim.run_sp(Lin, 2, 1e9, 2e9, false, false).unwrap();
    let err = sim.run_transient(1e-12, 5e-12).unwrap_err();
    assert!(err.to_string().contains("rustems fit --out-spice"));
    sim.transient_solver.options.allow_dc_only_snp = true;
    sim.run_transient(1e-12, 5e-12).unwrap();
    assert_eq!(sim.transient_solver.diagnostics[0].code, "dc_only_snp");
}

#[test]
fn passive_assignments_use_the_instance_scope_and_geometry() {
    let net = parse_netlist(
        "Param test
.params a=19 w=50u
.model plate C (cj=1p cjsw=1f)
.subckt test i o
.params a=4 w=3u l=2u s=1u ic_=0
.param cic0=1e-18 k=0
C1 i 0 c=cic0 ic=ic_
C2 i o plate l=l/s w=w/s scale=2
L1 i o l=(a + 1)*1p
R1 i o r = 'a+k*(v(2, 4))'
.ends
X1 x y test w=10u l=10u
X2 y z test a=2
.end",
    )
    .unwrap();
    assert_eq!(net.capacitors[0].capacitance, 1e-18);
    assert!((net.capacitors[1].capacitance - 2.0008e-10).abs() < 1e-22);
    assert!((net.capacitors[3].capacitance - 1.202e-11).abs() < 1e-23);
    assert_eq!(net.resistors[0].resistance, 4.0);
    assert_eq!(net.resistors[1].resistance, 2.0);
    assert_eq!(net.inductors[0].inductance, 5e-12);
    assert!(parse_netlist("active probe\nR1 a 0 r='1+2*(v(2,4))'\n.end").is_err());
}

#[test]
fn subcircuit_m_preserves_internal_nodes_and_real_parallel_noise() {
    let cell = "* M test
.param copies=2
.subckt cell p n
R1 p t 1k m=2
R2 t n 500
C1 p t 2p
.ends
.subckt pair p n
Xinner p n cell m=copies
.ends";
    let model = |m: &str| format!("{cell}\nXouter a 0 pair m={m}\n.end");
    for m in ["0", "-1", "1e999"] {
        assert!(parse_netlist(&model(m)).is_err());
    }
    let net = parse_netlist(&model("{copies+1}")).unwrap();
    assert_eq!(net.resistors.len(), 12);
    assert_ne!(net.resistors[0].n_neg, net.resistors[2].n_neg);
    let compare = |instance: &str| {
        let deck = format!("{cell}\nI1 0 a dc 1m ac 1\n{instance}\n.end");
        let mut sim = Simulator::from_spice(&deck).unwrap();
        let a = sim.netlist.find_node("a").unwrap();
        let dc = sim.run_dc_op().unwrap().solution[a - 1];
        let ac = sim.run_ac(Lin, 1, 1e8, 1e8).unwrap().solutions[0][a - 1];
        let noise = sim
            .run_noise(a, 0, "I1", Lin, 1, 1e8, 1e8)
            .unwrap()
            .onoise_spectrum[0];
        let tran = sim.run_transient(1e-10, 1e-9).unwrap();
        (dc, ac, noise, tran.waveforms.last().unwrap()[a - 1])
    };
    let weighted = "X1 a 0 pair m=1.5";
    let explicit = "X1 a 0 cell\nX2 a 0 cell\nX3 a 0 cell";
    let reflect =
        |instance: &str| sp(&format!("{cell}\nP1 a 0 z0=50\n{instance}"), 1e8).s_matrices[0][0];
    close(reflect(weighted), reflect(explicit));
    let a = compare(weighted);
    let b = compare(explicit);
    assert!((a.0 - b.0).abs() < 1e-12 && (a.3 - b.3).abs() < 1e-12);
    close(a.1, b.1);
    assert!((a.2 / b.2 - 1.0).abs() < 1e-12);
}

#[test]
fn ideal_floating_transformer_has_no_common_mode_transfer() {
    // The series LC blocks DC between ideal sources. At resonance it is
    // a short, leaving Vcd = Vab and Icd = -Iab.
    let mut res = sp(
        "P1 a 0\nP2 b 0\nP3 c 0\nP4 d 0\nE1 x d a b 1\nVprobe x y 0\nF1 a b Vprobe 1\nL1 y z 1n\nC1 z c 1p",
        1.0 / (2.0 * PI * 1e-21_f64.sqrt()),
    );
    res.set_diff_pairs(&[(1, 2), (3, 4)]).unwrap();
    let m = res.mixed_mode.unwrap();
    close(m.sdd[0][2], (1.0, 0.0));
    close(m.scc[0][0], (1.0, 0.0));
    close(m.scc[0][2], (0.0, 0.0));
    close(m.sdc[0][2], (0.0, 0.0));
    close(m.scd[0][2], (0.0, 0.0));
}

#[test]
fn perimeter_diode_has_its_own_depletion_charge() {
    let res = sp(
        "P1 a 0\nD1 a 0 edge pj=10u m=2\n.model edge D(is=1e-30 cjp=1n php=0.46 mjsw=0.26)",
        1e10,
    );
    let b = 50.0 * 2.0 * PI * 1e10 * 20e-15;
    let (re, im) = res.s_matrices[0][0];
    // Allow the diode's small DC regularization conductance.
    assert!((re - (1.0 - b * b) / (1.0 + b * b)).abs() < 1e-9);
    assert!((im + 2.0 * b / (1.0 + b * b)).abs() < 1e-9);
}

#[test]
fn capacitor_model_temperature_is_scoped_and_recomputed_on_sweep() {
    let mut net = parse_netlist(
        "MIM temp\n.model mim C(cj=1p tc1=0.01 tc2=1e-4 tnom=20)\n.temp 30\nC1 a 0 mim l=1 w=1\nC2 b 0 mim l=1 w=1 tc1=0\n.end"
    ).unwrap();
    assert!((net.capacitors[0].capacitance - 1.11e-12).abs() < 1e-25);
    assert!((net.capacitors[1].capacitance - 1.01e-12).abs() < 1e-25);
    net.set_temperature(40.0).unwrap();
    assert!((net.capacitors[0].capacitance - 1.24e-12).abs() < 1e-25);
}

#[test]
fn a_delay_line_does_not_change_an_unrelated_diode_bias() {
    let bias = "V1 bias 0 dc 0.6 portnum 1 z0 50\nD1 bias 0 rect\n.model rect D(is=1e-14 n=1)";
    let line = "P2 a 0\nP3 b 0\nT1 a 0 mid 0 td=10p z0=50\nT2 mid 0 b 0 td=20p z0=50";
    let combined = sp(&format!("{bias}\n{line}"), 1e9);
    close(combined.s_matrices[0][0], sp(bias, 1e9).s_matrices[0][0]);
    let angle = -2.0 * PI * 1e9 * 30e-12;
    close(combined.s_matrices[0][7], (angle.cos(), angle.sin()));
}
