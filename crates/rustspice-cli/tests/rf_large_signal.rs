// SPDX-License-Identifier: Apache-2.0
//! File-format, measurement and continuation tests through the public CLI.
#![deny(unsafe_code)]
use serde_json::{json, Value};
use std::{fs, path::PathBuf, process::Command};

struct Case(PathBuf);
impl Case {
    fn new(name: &str, deck: &str) -> Self {
        let path = std::env::temp_dir().join(format!("rustspice-rf-{name}-{}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("test.sp"), deck).unwrap();
        Self(path)
    }
    fn run(&self, args: &[&str], ok: bool) {
        let out = Command::new(env!("CARGO_BIN_EXE_rustspice"))
            .current_dir(&self.0)
            .args(["run", "test.sp", "--stats", "stats.json"])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(
            out.status.success(),
            ok,
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    fn read(&self, name: &str) -> Value {
        serde_json::from_slice(&fs::read(self.0.join(name)).unwrap()).unwrap()
    }
}
impl Drop for Case {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn near(v: &Value, expected: f64, tol: f64) {
    assert!(
        (v.as_f64().unwrap() - expected).abs() < tol,
        "{v} vs {expected}"
    );
}

#[test]
fn source_pull_preserves_available_power_and_obeys_mismatch_loss() {
    let c = Case::new(
        "source",
        "source pull\nP1 a 0 z0=50 type=sine dbm=-3 freq=1G
P2 a 0 z0=50
.hb fund=1G nharm=2
.sourcepull port=1 freq=1G rings=1 ring_pts=4 radius=0.5 sweep_pin=-5:5:5
.end",
    );
    c.run(&["--sweep-json", "source.json"], true);
    let doc = c.read("source.json");
    assert_eq!(doc["schema"], "rusteda.rf-sweep.v1");
    assert_eq!(doc["kind"], "source_pull");
    let points = doc["points"].as_array().unwrap();
    assert_eq!(points.len(), 15);
    for (i, p) in points.iter().enumerate() {
        let pin = 5. * ((i / 5) as f64 - 1.);
        let loss = if i % 5 == 0 {
            0.
        } else {
            10. * 0.75f64.log10()
        };
        near(&p["pin_dbm"], pin, 1e-10);
        near(&p["pout_dbm"], pin + loss, 1e-10);
        near(&p["gt_db"], loss, 1e-10);
    }
}
#[test]
fn nested_temperature_loadpull_is_identical_across_thread_counts() {
    let c = Case::new(
        "load",
        "load pull
P1 src 0 z0=50 type=sine freq=28G dbm={PIN_DBM}
R1 src out 1
P2 out 0 z0=50
.hb fund=28G nharm=3
.step param PIN_DBM list -8 -4
.step temp 25 75 50
.loadpull port=2 vswr_max=3 rings=2 ring_pts=4
.end",
    );
    for n in ["1", "4"] {
        c.run(&["--sweep-json", n, "--threads", n], true);
    }
    let one = c.read("1");
    assert_eq!(one, c.read("4"));
    assert_eq!(one["axes"]["temp_c"], json!([25., 75.]));
    assert_eq!(one["points"].as_array().unwrap().len(), 36);
    assert_eq!(one["optimum"]["gamma_opt_pout"], json!([0., 0.]));
    near(
        &one["optimum"]["max_pout_dbm"],
        -4. + 20. * (100f64 / 101.).log10(),
        1e-10,
    );
}
#[test]
fn decade_steps_and_harmonic_coordinates() {
    let c = Case::new(
        "dec",
        "decade sweep
P1 a 0 z0=50 type=sine freq=1G dbm=-8
R1 a b {r}
P2 b 0 z0=50
.hb fund=1G nharm=2
.step dec param r 2 1 10
.loadpull port=2 harmonic=2 rings=1 ring_pts=2 radius=0.5
.end",
    );
    c.run(&["--sweep-json", "dec.json"], true);
    let doc = c.read("dec.json");
    near(&doc["axes"]["params"]["r"][1], 10f64.sqrt(), 1e-12);
    assert_eq!(doc["points"].as_array().unwrap().len(), 9);
    assert_eq!(doc["points"][1]["gamma_harmonics"]["2"], json!([0.5, 0.]));
    assert!(
        doc["points"][8]["pout_dbm"].as_f64().unwrap()
            < doc["points"][0]["pout_dbm"].as_f64().unwrap()
    );
}
#[test]
fn measurements_and_fourier_across_domains() {
    let c = Case::new(
        "measure",
        "measure
P1 src 0 z0=50 type=sine freq=1G dbm=0
R1 src out 50
P2 out 0 z0=50
Vaux aux 0 0
Raux aux 0 1k
.dc Vaux 0 1 0.1
.tran 1p 4n
.ac lin 2 1G 2G
.sp lin 2 1G 2G
.hb fund=1G nharm=7
.meas dc dcmax max v(aux)
.meas tran hi max v(out) from=1n to=3n
.meas tran lo min v(out) td=2n
.meas tran pp pp v(out)
.meas tran rms rms v(out)
.meas tran avg avg v(out)
.meas tran at find v(out) at=3.25n
.meas tran rise find v(src) when v(out)=0.1 rise=2 td=0.1n
.meas tran fall find v(src) when v(out)=0.1 fall=last
.meas tran cross find v(src) when v(out)=0.1 cross=3
.meas tran derived param='hi - lo'
.meas ac amax max vm(out)
.meas sp smax max db(s(2,1))
.meas hb hout find v(out) at=1G
.four 1G v(out) i(P2) v(out)*v(out)
.end",
    );
    c.run(&["--hb-json", "hb.json", "--raw", "wave.raw"], true);
    let stats = c.read("stats.json");
    let m = &stats["measurements"];
    let v = 0.4f64.sqrt() / 3.;
    for key in ["hi", "at", "amax", "hout"] {
        near(&m[key], v, 1e-8);
    }
    for key in ["rise", "fall", "cross"] {
        near(&m[key], 0.2, 1e-8);
    }
    for key in ["derived", "pp"] {
        near(&m[key], 2. * v, 1e-8);
    }
    near(&m["lo"], -v, 1e-8);
    near(&m["dcmax"], 1., 1e-8);
    near(&m["avg"], 0., 1e-8);
    near(&m["rms"], v / 2f64.sqrt(), 1e-6);
    near(&m["smax"], 20. * (2f64 / 3.).log10(), 1e-10);
    let four = stats["fourier"].as_array().unwrap();
    assert_eq!(four.len(), 6);
    near(&four[0]["harmonics"][0]["mag"], v, 1e-6);
    near(&four[3]["thd_pct"], 0., 1e-8);
    near(&four[5]["dc"], v * v / 2., 1e-10);
    assert_eq!(four[0]["harmonics"].as_array().unwrap().len(), 9);
}
#[test]
fn shooting_sidecar_and_waveform_agree_with_nonlinear_hb() {
    let c = Case::new(
        "shoot",
        "rectifier
P1 src 0 z0=50 type=sine freq=100meg dbm=9
Vbias bias 0 1
Rb bias mid 120
C1 src mid 200p
D1 mid out d
.model d d(is=1e-12 n=1.1 cjo=1p tt=1p)
C2 out 0 5p
P2 out 0 z0=50
.hb fund=100meg nharm=23
.pss fund=100meg tstab=20n reltol=1e-8
.four 100meg v(out)
.end",
    );
    c.run(
        &["--pss-json", "pss", "--hb-json", "hb", "--raw", "wave.raw"],
        true,
    );
    let pss = c.read("pss");
    let hb = c.read("hb");
    assert_eq!(pss["schema"], "rustspice.pss.v1");
    assert_eq!(hb["schema"], "rustspice.hb.v1");
    assert_eq!(pss["solver_mode"], "shooting");
    assert!(pss["iterations"].as_u64().unwrap() > 0);
    near(
        &pss["summary"]["pout_dbm"],
        hb["summary"]["pout_dbm"].as_f64().unwrap(),
        1e-3,
    );
    near(
        &pss["summary"]["pae_pct"],
        hb["summary"]["pae_pct"].as_f64().unwrap(),
        0.005,
    );
    assert_eq!(c.read("stats.json")["fourier"][1]["analysis"], "pss");
    let raw = fs::read(c.0.join("wave.raw")).unwrap();
    assert!(String::from_utf8_lossy(&raw).contains("513"));
}
#[test]
fn strict_soa_returns_error_after_saving_excursions() {
    let c = Case::new(
        "soa",
        "limits
.subckt npn13G2 c b e s
Rce c e 1k
.ends
Xq c 0 0 0 npn13G2
Vcc c 0 5
.op
.end",
    );
    c.run(&["--soa-pdk", "ihp-sg13g2", "--strict-soa"], false);
    let stats = c.read("stats.json");
    let v = &stats["soa_violations"][0];
    assert_eq!(v["rule"], "vce_error");
    assert_eq!(v["severity"], "error");
    near(&v["measured"], 5., 1e-12);
    fs::write(c.0.join("limits.toml"), "[npn13G2]\nvce_error=6.0\n").unwrap();
    c.run(
        &[
            "--soa-pdk",
            "ihp-sg13g2",
            "--soa",
            "limits.toml",
            "--strict-soa",
        ],
        true,
    );
    assert_eq!(
        c.read("stats.json")["soa_violations"][0]["severity"],
        "warning"
    );
}

#[test]
fn rf_adjoints_are_opt_in_deterministic_and_fail_closed() {
    let c = Case::new(
        "adjoint",
        "adjoint CLI
P1 src 0 z0=50 type=sine freq=1G dbm=-6
R1 src out 20
C1 out 0 3p
P2 out 0 z0=50
.hb fund=1G nharm=3
.sp lin 2 1G 2G 1
.end",
    );
    c.run(
        &["--hb-json", "ordinary.json", "--sp-json", "plain.json"],
        true,
    );
    assert!(c.read("ordinary.json").get("adjoint").is_none());
    assert!(c.read("plain.json").get("metric_adjoints").is_none());
    for threads in ["1", "4"] {
        c.run(
            &[
                "--threads",
                threads,
                "--hb-json",
                "hb.json",
                "--hb-adjoint",
                "--hb-adjoint-json",
                &format!("adj{threads}.json"),
                "--sp-json",
                &format!("sp{threads}.json"),
                "--sp-adjoint",
                "--hb-adjoint-metrics",
                "pout_dbm,gain_db",
                "--adjoint-params",
                "R1.r,C1.c",
                "--adjoint-params",
                "P1.dbm",
            ],
            true,
        );
    }
    for prefix in ["adj", "sp"] {
        let bytes = |n| fs::read(c.0.join(format!("{prefix}{n}.json"))).unwrap();
        assert_eq!(bytes(1), bytes(4));
    }
    let grad = c.read("adj1.json");
    assert_eq!(grad["schema"], "rustspice.hb-adjoint.v1");
    assert_eq!(grad["adjoint_solves"], 2);
    assert_eq!(grad["factorizations"], 1);
    assert_eq!(
        grad["metrics"]["gain_db"]["d_params"]
            .as_object()
            .unwrap()
            .len(),
        3
    );
    assert_eq!(grad, c.read("hb.json")["adjoint"]);
    let sp = c.read("sp1.json");
    assert!(
        sp["metric_adjoints"]["frequencies"][1]["metrics"]["nf_db"]["d_phi_dp"]["R1.r"].is_number()
    );
    c.run(
        &[
            "--hb-adjoint-json",
            "standalone.json",
            "--hb-json",
            "side.json",
        ],
        true,
    );
    assert_eq!(
        c.read("standalone.json")["schema"],
        "rustspice.hb-adjoint.v1"
    );
    assert_eq!(c.read("side.json"), c.read("ordinary.json"));
    c.run(&["--hb-adjoint", "--hb-adjoint-metrics", "missing"], false);
    c.run(&["--sp-adjoint", "--adjoint-params", "R1.bogus"], false);
}
