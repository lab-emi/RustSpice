// SPDX-License-Identifier: Apache-2.0
#![deny(unsafe_code)]
use rustspice_solver::Simulator;
const CUBIC: &str = "Cubic two tone
P1 in 0 portnum=1 z0=50 type=twotone freq=28G dbm=-10 freq2=28.01G dbm2=-10
R1 in 0 50
B1 0 out I=0.1*v(in)-0.02*v(in)*v(in)*v(in)
P2 out 0 portnum=2 z0=50
.hb fund=(28G,28.01G) nharm=(3,3) maxorder=3
.end";
#[test]
fn cubic_two_tone() {
    let mut sim = Simulator::from_spice(CUBIC).unwrap();
    let spec = sim.netlist.rf.hb.clone().unwrap();
    let hb = sim.run_hb(&spec, None, 2000).unwrap();
    let gmres = sim.run_hb(&spec, None, 0).unwrap();
    println!("{:?}", hb.summary);
    let fundamental = 0.1_f64 * 0.1 - 2.25 * 0.02 * 0.1f64.powi(3);
    let im = 0.75 * 0.02 * 0.1f64.powi(3);
    let imd = 20. * (im / fundamental).log10();
    let out = 10. * (25e3 * fundamental.powi(2)).log10();
    for data in [hb, gmres] {
        assert_eq!(data.samples.len(), 256);
        assert!((data.summary.imd3_dbc.unwrap() - imd).abs() < 1e-4);
        assert!((data.summary.iip3_dbm.unwrap() - (-10. - imd / 2.)).abs() < 1e-4);
        assert!((data.summary.oip3_dbm.unwrap() - (out - imd / 2.)).abs() < 1e-4);
    }
}

fn hb(text: &str, threshold: usize) -> rustspice_solver::hb::Spectrum {
    let mut sim = Simulator::from_spice(text).unwrap();
    let spec = sim.netlist.rf.hb.clone().unwrap();
    sim.run_hb(&spec, None, threshold).unwrap()
}

#[test]
fn thevenin_phase_power_ac_and_transient() {
    use std::f64::consts::TAU;
    for z in ["50", "50+j20", "50-20j"] {
        let text=format!("port test\nP1 a 0 z0={z} type=sine freq=1G dbm=0 phase=30\nR1 a 0 50\n.hb fund=1G nharm=5\n.ac lin 1 1G 1G\n.tran 2p 10n\n.end");
        let mut sim = Simulator::from_spice(&text).unwrap();
        let data = hb(&text, 2000);
        let [re, im] = data.node_phasors["a"][1];
        let ac = sim
            .run_ac(rustspice_core::AcSweepType::Lin, 1, 1e9, 1e9)
            .unwrap()
            .solutions[0][0];
        assert!((ac.0 + im).abs() < 1e-10 && (ac.1 - re).abs() < 1e-10);
        let t = sim.run_transient(2e-12, 10e-9).unwrap();
        for (i, x) in t.time_points.iter().zip(t.waveforms.iter()).rev().take(500) {
            let phase = TAU * 1e9 * i;
            assert!(
                (re * phase.cos() - im * phase.sin() - x[0]).abs() < 4e-5,
                "{z}: {x:?}"
            );
        }
        let p = &data.ports[0];
        assert!((p.pav_w - 0.001).abs() < 1e-15);
        let [a, b] = p.a[1];
        let [c, d] = p.b[1];
        assert!((a * a + b * b - c * c - d * d - p.pin_w).abs() < 1e-15);
        let op = sim.run_dc_op().unwrap();
        assert!(op.solution[0].abs() < 1e-12);
    }
}

#[test]
fn harmonic_short_open_and_impedance() {
    let input="harmonic load\nP1 x 0 type=sine freq=1g dbm=0 z0=50\nB1 0 out i=v(x)*v(x)\nP2 out 0 z0=50 ";
    let run = |load: &str| {
        hb(
            &format!("{input}{load}\nR1 out 0 50\n.hb fund=1g nharm=3\n.end"),
            2000,
        )
        .node_phasors["out"][2][0]
    };
    assert!(run("gamma_h2=(-1,0)").abs() < 1e-10);
    assert!((run("gamma_h2=(1,0)") + 10.).abs() < 1e-8);
    assert!((run("z_h2=0.1+0j") + 0.2 / (10. + 1. / 50.)).abs() < 1e-8);
}

/// `out` is driven by an ideal current source, so `R2` keeps an open port from floating.
fn terminated_cubic(load: &str, threshold: usize) -> rustspice_solver::hb::Spectrum {
    let port = "P2 out 0 portnum=2 z0=50";
    assert!(CUBIC.contains(port));
    hb(
        &CUBIC.replace(port, &format!("R2 out 0 50\n{port} {load}")),
        threshold,
    )
}

#[test]
fn two_tone_harmonic_terminations_cover_a_zone_and_leave_in_band_im3_alone() {
    // A cubic gives |IM3| = 0.75 g3 A^3 and |H1| = g1 A - 2.25 g3 A^3 of current, and both see
    // the 25 Ohm of R2 in parallel with the fundamental termination of P2.
    let fundamental = 0.1_f64 * 0.1 - 2.25 * 0.02 * 0.1f64.powi(3);
    let im = 0.75 * 0.02 * 0.1f64.powi(3);
    let imd = 20. * (im / fundamental).log10();
    let volts = |data: &rustspice_solver::hb::Spectrum, orders: [i32; 2]| {
        let mirror = orders.map(|k| -k);
        let h = data
            .harmonics
            .iter()
            .find(|h| h.orders == orders || h.orders == mirror)
            .unwrap();
        let [re, im] = data.node_phasors["out"][h.index];
        re.hypot(im)
    };
    for threshold in [2000, 0] {
        let matched = terminated_cubic("", threshold);
        for load in ["gamma_h3=(1,0)", "gamma_h3=(-1,0)", "z_h3=5+j40"] {
            let data = terminated_cubic(load, threshold);
            let summary = &data.summary;
            assert!((summary.imd3_dbc.unwrap() - imd).abs() < 1e-4, "{load}");
            for (value, reference) in [
                (summary.iip3_dbm, matched.summary.iip3_dbm),
                (summary.oip3_dbm, matched.summary.oip3_dbm),
            ] {
                assert!((value.unwrap() - reference.unwrap()).abs() < 1e-6, "{load}");
            }
            for orders in [[1, 0], [0, 1], [2, -1], [-1, 2]] {
                let (v, reference) = (volts(&data, orders), volts(&matched, orders));
                assert!((v / reference - 1.).abs() < 1e-6, "{load} {orders:?}");
            }
        }
        // The termination still reaches every product of the third zone.
        let open = terminated_cubic("gamma_h3=(1,0)", threshold);
        let short = terminated_cubic("gamma_h3=(-1,0)", threshold);
        for orders in [[3, 0], [2, 1], [1, 2], [0, 3]] {
            let reference = volts(&matched, orders);
            assert!(reference > 1e-6);
            assert!((volts(&open, orders) / reference - 2.).abs() < 1e-6);
            assert!(volts(&short, orders) < 1e-6 * reference);
        }
        // The in-band IM3 tones follow the fundamental termination instead.
        let short = terminated_cubic("gamma_h1=(-1,0)", threshold);
        assert!(volts(&short, [2, -1]) < 1e-6 * volts(&matched, [2, -1]));
        assert!((volts(&short, [2, 1]) / volts(&matched, [2, 1]) - 1.).abs() < 1e-6);
    }
}

#[test]
fn second_harmonic_termination_leaves_the_two_tone_baseband_alone() {
    let run = |load: &str| {
        let data = hb(
            &format!(
                "square law two tone
P1 in 0 z0=50 type=twotone freq=1G dbm=-10 freq2=1.01G dbm2=-10
R1 in 0 50
B1 0 out I=v(in)*v(in)
R2 out 0 50
P2 out 0 z0=50 {load}
.hb fund=(1G,1.01G) nharm=(2,2) maxorder=2
.end"
            ),
            2000,
        );
        let volts = |sum: i32, difference: bool| {
            let h = data
                .harmonics
                .iter()
                .find(|h| {
                    h.index > 0
                        && h.orders.iter().sum::<i32>().abs() == sum
                        && (h.orders[0] * h.orders[1] < 0) == difference
                })
                .unwrap();
            let [re, im] = data.node_phasors["out"][h.index];
            re.hypot(im)
        };
        (volts(0, true), volts(2, false))
    };
    let (baseband, second) = run("");
    // (A cos a + A cos b)^2 holds A^2 cos(a - b), across 25 Ohm.
    assert!((baseband - 25. * 0.01).abs() < 1e-8, "{baseband}");
    let (kept, shorted) = run("gamma_h2=(-1,0)");
    assert!((kept / baseband - 1.).abs() < 1e-9 && shorted < 1e-9 * second);
    let (kept, opened) = run("gamma_h2=(1,0)");
    assert!((kept / baseband - 1.).abs() < 1e-9 && (opened / second - 2.).abs() < 1e-6);
}

#[test]
fn shooting_rectifier_closes_period_against_harmonic_balance() {
    let deck = "rectifier
P1 src 0 portnum=1 z0=50 type=sine freq=100meg dbm=9
Vbias bias 0 1
Rb bias mid 120
C1 src mid 200p
D1 mid out d
.model d d(is=1e-12 n=1.1 cjo=1p tt=1p)
C2 out 0 5p
P2 out 0 portnum=2 z0=50
.hb fund=100meg nharm=23
.pss fund=100meg tstab=20n reltol=1e-8
.end";
    let mut sim = Simulator::from_spice(deck).unwrap();
    let spec = sim.netlist.rf.pss.clone().unwrap();
    let pss = sim.run_pss(&spec).unwrap();
    assert!(pss.iterations > 0 && pss.residual_norm < 1e-8);
    let data = hb(deck, 2000);
    assert!((pss.summary.pout_dbm.unwrap() - data.summary.pout_dbm.unwrap()).abs() < 1e-3);
    assert!((pss.summary.pae_pct.unwrap() - data.summary.pae_pct.unwrap()).abs() < 0.005);
    let tran = sim.run_transient(1e-11, 6e-7).unwrap();
    let last = &tran.waveforms[tran.waveforms.len() - 1001..];
    let out = sim.netlist.find_node("out").unwrap() - 1;
    let peak = last
        .iter()
        .enumerate()
        .map(|(i, x)| {
            num_complex::Complex64::from_polar(x[out], -std::f64::consts::TAU * i as f64 / 1000.)
        })
        .sum::<num_complex::Complex64>()
        .norm()
        / 500.;
    assert!((10. * (10. * peak * peak).log10() - pss.summary.pout_dbm.unwrap()).abs() < 1e-3);
}

#[test]
fn line_and_s_parameter_termination() {
    let data=hb("line\nP1 x 0 type=sine freq=1G dbm=0 z0=50\nT1 x 0 y 0 Z0=50 TD=125p\nP2 y 0 z0=50\n.hb fund=1G nharm=4\n.end",2000);
    assert!(data.summary.pout_dbm.unwrap().abs() < 1e-8);
    assert!((data.summary.am_pm_deg.unwrap() + 45.).abs() < 1e-8);
    let path = std::env::temp_dir().join(format!("rustspice-hb-{}.s1p", std::process::id()));
    std::fs::write(&path, "# GHz S RI R 50\n0 0 0\n2 0.4 0\n").unwrap();
    let deck=format!("interpolation\nP1 x 0 type=sine freq=1G dbm=0 z0=50\nR1 x y 1\nP2 y 0 z0=50 z_file=\"{}\"\n.hb fund=1G nharm=2\n.end",path.display());
    let data = hb(&deck, 2000);
    let y = (1. / 50. + 0.6 / 1.4 / 50.) * 0.5;
    let expected = (0.4f64).sqrt() / (1. + 51. * y);
    assert!((data.node_phasors["y"][1][1] + expected).abs() < 1e-10);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn large_ladder_gmres_continuation_matches_sparse_lu() {
    let mut deck = String::from("large nonlinear ladder\nP1 n0 0 type=sine freq=1g dbm=-4 z0=50\n");
    for i in 1..=140 {
        deck.push_str(&format!("R{i} n{} n{i} 0.05\nC{i} n{i} 0 1f\n", i - 1));
    }
    deck.push_str(
        "B1 n140 0 i=0.1*v(n140)*v(n140)*v(n140)\nP2 n140 0 z0=50\n.hb fund=1g nharm=7\n.end",
    );
    let mut sim = Simulator::from_spice(&deck).unwrap();
    let spec = sim.netlist.rf.hb.clone().unwrap();
    let a = sim.run_hb(&spec, None, 2000).unwrap();
    assert_eq!(a.solver_mode, "gmres");
    let b = sim.run_hb(&spec, None, 5000).unwrap();
    for (x, y) in a.solution.iter().zip(&b.solution) {
        assert!((x - y).abs() < 1e-9)
    }
    assert_eq!(
        sim.run_hb(&spec, Some(&a.solution), 2000)
            .unwrap()
            .iterations,
        0
    );
}

#[test]
fn invalid_frequency_grids_and_loads_are_rejected() {
    for card in [
        ".hb fund=0 nharm=7",
        ".hb fund=(1G,2G) nharm=2",
        ".hb fund=1G nharm=2 oversample=0",
        ".pss fund=1G method=unknown",
        ".step param x 0 10 0",
        ".loadpull port=2 center=(2,0)",
        "P3 b 0 z0=50 gamma_h2=(-1,0) z_h2=1",
        "P3 b 0 type=twotone freq=1g dbm=0",
    ] {
        let text = format!("invalid\nR1 a 0 5\n{card}\n.end");
        assert!(Simulator::from_spice(&text).is_err(), "{card}");
    }
    let mut sim =
        Simulator::from_spice("dependent\nR1 a 0 5\n.hb fund=(1G,2G) nharm=(3,3)\n.end").unwrap();
    let spec = sim.netlist.rf.hb.clone().unwrap();
    assert!(sim.run_hb(&spec, None, 2000).is_err());
}

#[test]
fn frequency_stamps_match_independent_ac_sweep() {
    let path =
        std::env::temp_dir().join(format!("rustspice-hb-through-{}.s2p", std::process::id()));
    std::fs::write(
        &path,
        "# GHz S RI R 50\n0 0 0 0.9 0 0.9 0 0 0\n40 0 0 0.6 -0.5 0.6 -0.5 0 0\n",
    )
    .unwrap();
    let raw = format!("Y1 a b 0 file=\"{}\"", path.display());
    for line in [
        raw.as_str(),
        "O1 a 0 b 0 cable\n.model cable LTRA(R=2 L=250n G=1m C=100p LEN=0.02)",
        "L1 a 0 200p\nL2 b 0 300p\nK1 L1 L2 0.65",
        "E1 en 0 a 0 0.5\nR1 en b 25\nG1 0 b a 0 1m",
        "V1 a n 0\nR1 n 0 50\nF1 0 b V1 1.5\nH1 h 0 V1 12\nR2 h b 25",
    ] {
        let text=format!("linear RF\nP1 a 0 type=sine freq=28g dbm=-6 phase=20 z0=50\n{line}\nP2 b 0 z0=50\n.hb fund=28g nharm=3\n.end");
        let mut sim = Simulator::from_spice(&text).unwrap();
        let k = sim.netlist.find_node("b").unwrap() - 1;
        let ac = sim
            .run_ac(rustspice_core::AcSweepType::Lin, 1, 28e9, 28e9)
            .unwrap()
            .solutions[0][k];
        let h = hb(&text, 2000);
        let [re, im] = h.node_phasors["b"][1];
        assert!(
            (ac.0 + im).hypot(ac.1 - re) < 1e-10,
            "{line} AC {ac:?}, HB {re} {im}"
        );
        assert!(ac.0.hypot(ac.1) > 1e-6);
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn shooting_rejects_incommensurate_rf_drives() {
    let mut sim = Simulator::from_spice(&CUBIC.replace(
        ".hb fund=(28G,28.01G) nharm=(3,3) maxorder=3",
        ".pss fund=28G",
    ))
    .unwrap();
    let pss = sim.netlist.rf.pss.clone().unwrap();
    assert!(sim
        .run_pss(&pss)
        .unwrap_err()
        .to_string()
        .contains("commensurate"));
}
