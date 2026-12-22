// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors
//! Independent, converged-circuit central differences of the RF adjoints.
#![deny(unsafe_code)]
use rustspice_core::AcSweepType::Lin;
use rustspice_solver::{
    hb::{adjoint::AdjointOptions, Spectrum},
    Simulator, SpResult,
};
use std::fs;

const MOS: &str = "biased MOS with lossy output match
Vdd dd 0 2.5
Vbias bias 0 0.81
I1 d 0 0.2m
P1 src 0 z0=50 type=sine freq=28G dbm=-15
Cin src g 1p
Rg bias g 1000
M1 d g e 0 nch w=20u l=0.25u m=2
.model nch nmos(level=1 vto=0.4 kp=50u lambda=0.07 cgso=0.5n cgdo=0.1n)
Re e 0 18
Ce e 0 0.6p
Rd dd d 80
Cout d fp 1p
T1 fp 0 term 0 z0=60 td=9p
L1 term q 0.18n
R1 q out 8
Rload out 0 135
P2 out 0 z0=50
.hb fund=28G nharm=5
.end";

fn check(a: f64, b: f64, tol: f64) {
    let rel = (a - b).abs() / a.abs().max(b.abs()).max(1e-30);
    assert!(
        rel < tol,
        "adjoint {a:e}, reference {b:e}, relative error {rel:e}"
    );
}
fn db(s: (f64, f64)) -> f64 {
    20. * s.0.hypot(s.1).log10()
}
fn sp(deck: &str, specs: &[String]) -> SpResult {
    let mut sim = Simulator::from_spice(deck).unwrap();
    if specs.is_empty() {
        sim.run_sp(Lin, 1, 28e9, 28e9, true, false).unwrap()
    } else {
        sim.run_sp_adjoint(Lin, 1, 28e9, 28e9, true, specs).unwrap()
    }
}
fn small(r: &SpResult, key: &str) -> f64 {
    match key {
        "s11_db" => db(r.s_matrices[0][0]),
        "s21_db" => db(r.s_matrices[0][2]),
        "rollett_k" => r.rollett_k[0],
        "mag_msg_db" => r.mag_msg_db[0],
        "nf_db" => r.nf_db[0],
        "sdd21_db" => db(r.mixed_mode.as_ref().unwrap().sdd[0][2]),
        _ => panic!("{key}"),
    }
}
const OBJECTIVES: [&str; 5] = ["s11_db", "s21_db", "rollett_k", "mag_msg_db", "nf_db"];

#[test]
fn active_bias_and_line_total_derivatives() {
    let settings = [
        ("M1.w", "w=20u", "w=", 20e-6, 2e-9),
        ("M1.l", "l=0.25u", "l=", 2.5e-7, 1e-11),
        ("M1.m", "m=2\n.model", "m=", 2., 2e-4),
        ("Vbias.dc", "0.81", "", 0.81, 3e-6),
        ("I1.dc", "0.2m", "", 2e-4, 2e-8),
        ("Re.r", "e 0 18", "e 0 ", 18., 8e-4),
        ("Ce.c", "0.6p", "", 6e-13, 3e-17),
        ("L1.l", "0.18n", "", 1.8e-10, 1e-14),
        ("T1.z0", "z0=60", "z0=", 60., 3e-3),
        ("T1.td", "td=9p", "td=", 9e-12, 1e-16),
    ];
    let specs: Vec<_> = settings.iter().map(|t| t.0.to_string()).collect();
    let result = sp(MOS, &specs);
    let point = &result.metric_adjoints.as_ref().unwrap().frequencies[0];
    for (name, old, prefix, value, h) in settings {
        let run = |d| {
            sp(
                &MOS.replacen(
                    old,
                    &format!(
                        "{prefix}{:e}{}",
                        value + d,
                        if name == "M1.m" { "\n.model" } else { "" }
                    ),
                    1,
                ),
                &[],
            )
        };
        let (plus, minus) = (run(h), run(-h));
        for key in OBJECTIVES {
            let m = &point.metrics[key];
            check(m.value, small(&result, key), 1e-12);
            check(
                m.d_phi_dp[name],
                (small(&plus, key) - small(&minus, key)) / (2. * h),
                1e-5,
            );
        }
    }
}

fn network(tag: &str, deck: &str, f: f64, yr: f64, yi: f64) -> String {
    let file = std::env::temp_dir().join(format!(
        "rustspice-adjoint-{tag}-{}.s2p",
        std::process::id()
    ));
    fs::write(&file,format!("# GHz Y RI R 50\n0 0.02 0 -0.02 0 -0.02 0 0.02 0\n{f} 0.016 0.003 {yr} {yi} -0.009 0.003 0.017 0.005\n56 0.019 0.02 -0.012 0.011 -0.013 0.012 0.017 0.01\n")).unwrap();
    deck.replace("test.s2p", file.to_str().unwrap())
}
fn cleanup(tag: &str) {
    fs::remove_file(std::env::temp_dir().join(format!(
        "rustspice-adjoint-{tag}-{}.s2p",
        std::process::id()
    )))
    .unwrap();
}
#[test]
fn twiss_and_mixed_mode_real_coordinates() {
    for mixed in [false, true] {
        let run = |yr, yi, r: f64| {
            let mut deck=format!("two unequal paths\nP1 a 0 z0=50\nP2 b 0 z0=50\nR1 a c {r}\nY1 c b 0 file=\"test.s2p\"\nRsh c 0 80\n");
            if mixed {
                deck.push_str("P3 d 0 z0=50\nP4 e 0 z0=50\nR2 c d 40\nR3 b e 70\nC1 d a 0.1p\n");
            }
            let mut result = sp(&network("sp", &deck, 28., yr, yi), &["R1.r".into()]);
            if mixed {
                result.set_diff_pairs(&[(1, 2), (3, 4)]).unwrap();
            }
            result
        };
        let base = run(-0.012, 0.004, 35.);
        let point = &base.metric_adjoints.as_ref().unwrap().frequencies[0];
        for (i, h) in [1e-7, 1e-7, 0.001].into_iter().enumerate() {
            let at = |v| {
                let mut x = [-0.012, 0.004, 35.];
                x[i] += v;
                run(x[0], x[1], x[2])
            };
            let (a, b) = (at(h), at(-h));
            for &key in if mixed {
                &["sdd21_db"][..]
            } else {
                &OBJECTIVES[..]
            } {
                let metric = &point.metrics[key];
                let pred = if i < 2 {
                    metric.d_phi_dy[0].d_phi_dy[2][i]
                } else {
                    metric.d_phi_dp["R1.r"]
                };
                check(pred, (small(&a, key) - small(&b, key)) / (2. * h), 1e-5);
            }
            if mixed && i < 2 {
                let (r, j) = point.sdd_adjoints[0].ds_dy[2][2];
                let get = |p: &SpResult| p.mixed_mode.as_ref().unwrap().sdd[0][2];
                check(
                    if i == 0 { r } else { -j },
                    (get(&a).0 - get(&b).0) / (2. * h),
                    1e-5,
                );
                check(
                    if i == 0 { j } else { r },
                    (get(&a).1 - get(&b).1) / (2. * h),
                    1e-5,
                );
            }
        }
    }
    cleanup("sp");
}

fn hb(deck: &str, threshold: usize, opts: Option<&AdjointOptions>) -> Spectrum {
    let mut sim = Simulator::from_spice(deck).unwrap();
    let spec = sim.netlist.rf.hb.clone().unwrap();
    if let Some(o) = opts {
        sim.run_hb_adjoint(&spec, None, threshold, o).unwrap()
    } else {
        sim.run_hb(&spec, None, threshold).unwrap()
    }
}

#[test]
fn one_factorization_and_peak_and_direct_terms() {
    let names = [
        "Vdd.dc", "I1.dc", "P1.dbm", "P1.z0", "P2.z0", "T1.z0", "T1.td", "M1.w", "M1.l", "M1.m",
        "Vbias.dc", "Re.r", "Ce.c", "R1.r", "Cin.c", "Rg.r", "Rd.r", "L1.l", "Cout.c", "Rload.r",
    ];
    let opts = AdjointOptions {
        params: names.map(String::from).to_vec(),
        peaks: vec!["M1.vds".into()],
        ..Default::default()
    };
    let result = hb(MOS, usize::MAX, Some(&opts));
    let adj = result.adjoint.unwrap();
    assert_eq!(adj.factorizations, 1);
    assert_eq!(adj.adjoint_solves, adj.metrics.len());
    assert_eq!(adj.metrics["pae_pct"].d_params.len(), 20);
    assert!(
        !adj.metrics["vds_pk:M1"]
            .peak_info
            .as_ref()
            .unwrap()
            .tied_peak
    );
    for (name, old, prefix, value, h) in [
        ("P1.dbm", "dbm=-15", "dbm=", -15., 0.001),
        ("P1.z0", "z0=50 type", "z0=", 50., 0.002),
        ("Vdd.dc", "2.5", "", 2.5, 0.0001),
        ("M1.w", "w=20u", "w=", 20e-6, 2e-9),
        ("T1.z0", "z0=60", "z0=", 60., 0.003),
        ("T1.td", "td=9p", "td=", 9e-12, 1e-16),
    ] {
        let at = |d| {
            hb(
                &MOS.replacen(
                    old,
                    &format!(
                        "{prefix}{:e}{}",
                        value + d,
                        if name == "P1.z0" { " type" } else { "" }
                    ),
                    1,
                ),
                usize::MAX,
                None,
            )
        };
        let (a, b) = (at(h), at(-h));
        let pk = |s: &Spectrum| {
            let sim = Simulator::from_spice(MOS).unwrap();
            let id = |name| sim.netlist.find_node(name).unwrap() - 1;
            s.samples
                .iter()
                .map(|x| (x[id("d")] - x[id("e")]).abs())
                .fold(0., f64::max)
        };
        let mut vals = vec![
            (
                "pae_pct",
                a.summary.pae_pct.unwrap(),
                b.summary.pae_pct.unwrap(),
            ),
            ("vds_pk:M1", pk(&a), pk(&b)),
        ];
        if name != "Vdd.dc" {
            vals.push((
                "pout_dbm",
                a.summary.pout_dbm.unwrap(),
                b.summary.pout_dbm.unwrap(),
            ));
        }
        if name == "P1.dbm" {
            vals.push((
                "gain_db",
                a.summary.gain_db.unwrap(),
                b.summary.gain_db.unwrap(),
            ));
        }
        for (key, plus, minus) in vals {
            check(
                adj.metrics[key].d_params[name],
                (plus - minus) / (2. * h),
                1e-5,
            );
        }
    }
}

#[test]
fn two_tone_direct_and_matrix_free_match_complex_em_and_intercepts() {
    let deck = "two-tone nonlinear stage
P1 in 0 z0=50 type=twotone freq=28G dbm=-10 freq2=28.01G dbm2=-11
R1 in 0 55
B1 0 out I=0.1*v(in)-0.25*v(in)*v(in)*v(in)
Y1 out n 0 file=\"test.s2p\"
P2 n 0 z0=50
.hb fund=(28G,28.01G) nharm=(3,3) maxorder=3
.end";
    let opts = AdjointOptions {
        params: vec!["P1.dbm".into(), "R1.r".into()],
        metrics: vec!["imd3_dbc".into(), "iip3_dbm".into(), "oip3_dbm".into()],
        ..Default::default()
    };
    let at = |r, i| network("tt", deck, 28., r, i);
    let base = at(-0.012, 0.004);
    let lu = hb(&base, usize::MAX, Some(&opts)).adjoint.unwrap();
    let gm = hb(&base, 0, Some(&opts)).adjoint.unwrap();
    assert_eq!(gm.factorizations, 0);
    for &key in &["imd3_dbc", "iip3_dbm", "oip3_dbm"] {
        let (l, r) = (&lu.metrics[key], &gm.metrics[key]);
        for (name, &d) in &l.d_params {
            check(d, r.d_params[name], 1e-9);
        }
        let get = |s: Spectrum| {
            match key {
                "imd3_dbc" => s.summary.imd3_dbc,
                "iip3_dbm" => s.summary.iip3_dbm,
                _ => s.summary.oip3_dbm,
            }
            .unwrap()
        };
        let h = 1e-4;
        let param = |v: f64| {
            get(hb(
                &base.replacen("dbm=-10", &format!("dbm={v}"), 1),
                usize::MAX,
                None,
            ))
        };
        check(
            l.d_params["P1.dbm"],
            (param(-10. + h) - param(-10. - h)) / (2. * h),
            1e-5,
        );
        // All positive-frequency bins sample the same linearly interpolated
        // Y table. Chain the middle knot's hat function through every bin.
        for coordinate in 0..2 {
            let slope = |m: &rustspice_solver::hb::adjoint::Metric| {
                m.d_em_y[0]
                    .harmonics
                    .iter()
                    .map(|h| {
                        let weight = (1. - (h.harmonic.freq_hz / 28e9 - 1.).abs()).max(0.);
                        weight * h.d_phi_dy[2][coordinate]
                    })
                    .sum::<f64>()
            };
            check(slope(l), slope(r), 1e-9);
            let d = 1e-7;
            let eval = |v: f64| {
                let path = if coordinate == 0 {
                    at(-0.012 + v, 0.004)
                } else {
                    at(-0.012, 0.004 + v)
                };
                get(hb(&path, usize::MAX, None))
            };
            check(slope(l), (eval(d) - eval(-d)) / (2. * d), 1e-5);
            at(-0.012, 0.004);
        }
    }
    cleanup("tt");
}

#[test]
fn two_tone_port_reference_follows_the_harmonic_zone_of_each_product() {
    // IM3 and the second-order products reach the output through both nonlinear stages, so
    // d(IMD3)/d(P2.z0) needs the right termination derivative in zones 0, 1, 2 and 3.
    let deck = "two-tone stage with harmonic terminations
P1 in 0 z0=50 type=twotone freq=28G dbm=-10 freq2=28.01G dbm2=-11
R1 in 0 55
B1 0 out I=0.1*v(in)-0.25*v(in)*v(in)*v(in)+0.05*v(in)*v(in)-0.004*v(out)*v(out)+0.002*v(out)*v(out)*v(out)
R2 out 0 70
P2 out 0 z0=50 LOAD
.hb fund=(28G,28.01G) nharm=(3,3) maxorder=3
.end";
    let opts = AdjointOptions {
        params: vec!["P2.z0".into(), "P1.z0".into()],
        metrics: vec!["imd3_dbc".into(), "gt_db".into(), "oip3_dbm".into()],
        ..Default::default()
    };
    let file = std::env::temp_dir().join(format!("rustspice-zone-{}.s1p", std::process::id()));
    fs::write(
        &file,
        "# GHz S RI R 50\n0 0.3 0.1\n28 0.2 0.1\n90 -0.3 0.4\n",
    )
    .unwrap();
    for load in [
        String::new(),
        "gamma_h3=(1,0)".into(),
        "gamma_h2=(-1,0) gamma_h3=(1,0)".into(),
        "gamma_h1=(0.2,0.3) z_h2=5+j40".into(),
        format!("z_file=\"{}\"", file.display()),
    ] {
        let at = |z: f64| {
            let port = format!("P2 out 0 z0={z}");
            let deck = deck.replace("LOAD", &load);
            hb(&deck.replace("P2 out 0 z0=50", &port), usize::MAX, None).summary
        };
        let base = deck.replace("LOAD", &load);
        let lu = hb(&base, usize::MAX, Some(&opts)).adjoint.unwrap();
        let gm = hb(&base, 0, Some(&opts)).adjoint.unwrap();
        let h = 1e-3;
        let (plus, minus) = (at(50. + h), at(50. - h));
        for (key, a, b) in [
            ("imd3_dbc", plus.imd3_dbc, minus.imd3_dbc),
            ("gt_db", plus.gt_db, minus.gt_db),
            ("oip3_dbm", plus.oip3_dbm, minus.oip3_dbm),
        ] {
            let slope = (a.unwrap() - b.unwrap()) / (2. * h);
            let d = lu.metrics[key].d_params["P2.z0"];
            assert!(
                (d - slope).abs() < 1e-6 * slope.abs().max(1e-2),
                "{load} {key}: adjoint {d:e}, reference {slope:e}"
            );
            let other = gm.metrics[key].d_params["P2.z0"];
            assert!((d - other).abs() < 1e-8 * d.abs().max(1e-2), "{load} {key}");
        }
    }
    fs::remove_file(file).unwrap();
}

#[test]
fn hierarchical_and_unknown_parameters() {
    let deck = "subckt
.subckt stage a b scale=2
R1 a b {scale*30}
.ends
P1 x 0 z0=50
X1 x y stage
P2 y 0 z0=50
.end";
    let grad = sp(deck, &["X1.scale".into(), "R1_X1.r".into(), "X1.m".into()]);
    let metric = &grad.metric_adjoints.unwrap().frequencies[0].metrics["nf_db"];
    check(
        metric.d_phi_dp["X1.scale"],
        30. * metric.d_phi_dp["R1_X1.r"],
        1e-8,
    );
    check(
        metric.d_phi_dp["X1.m"],
        -60. * metric.d_phi_dp["R1_X1.r"],
        1e-8,
    );
    let mut sim = Simulator::from_spice(deck).unwrap();
    assert!(sim
        .run_sp_adjoint(Lin, 1, 1e9, 1e9, false, &["X1.unknown".into()])
        .unwrap_err()
        .to_string()
        .contains("X1.unknown"));
    let mut sim = Simulator::from_spice(MOS).unwrap();
    let spec = sim.netlist.rf.hb.clone().unwrap();
    let opts = AdjointOptions {
        metrics: vec!["no_such_metric".into()],
        ..Default::default()
    };
    assert!(sim
        .run_hb_adjoint(&spec, None, 0, &opts)
        .unwrap_err()
        .to_string()
        .contains("no_such_metric"));
}

#[test]
fn wrapper_parameters_drive_frequency_dependent_stamps() {
    let deck = MOS.replace(
        "T1 fp 0 term 0 z0=60 td=9p",
        "Xmatch fp term match\n.subckt match a b impedance=60 delay=9p\nT1 a 0 b 0 z0={impedance} td={delay}\n.ends match",
    );
    let specs = [
        "Xmatch.impedance",
        "T1_Xmatch.z0",
        "Xmatch.delay",
        "T1_Xmatch.td",
    ]
    .map(String::from);
    let point = sp(&deck, &specs)
        .metric_adjoints
        .unwrap()
        .frequencies
        .remove(0);
    let opts = AdjointOptions {
        params: specs.to_vec(),
        ..Default::default()
    };
    let adj = hb(&deck, usize::MAX, Some(&opts)).adjoint.unwrap();
    for [wrapped, flat] in specs.as_chunks::<2>().0 {
        for grad in [
            &point.metrics["s21_db"].d_phi_dp,
            &point.metrics["nf_db"].d_phi_dp,
            &adj.metrics["pae_pct"].d_params,
            &adj.metrics["pout_dbm"].d_params,
        ] {
            assert_ne!(grad[flat], 0.);
            check(grad[wrapped], grad[flat], 1e-8);
        }
    }
}
