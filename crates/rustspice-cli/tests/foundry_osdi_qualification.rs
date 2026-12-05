//! Live G18 gate. Run this ignored test with the PDK roots and Verilog-A source
//! configured as described in docs/foundry-qualification.md.

#[path = "../src/bench/rawfile.rs"]
#[allow(dead_code)]
mod rawfile;

use rawfile::{read_file, Plot, PlotKind};
use serde::Serialize;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Instant;

const MAX_ERROR_PCT: f64 = 0.5;
const MIN_SPEEDUP: f64 = 1.5;
const BENCH_SAMPLES: usize = 3;
const BENCH_THREADS: &str = "1";
const NS: f64 = 1e-9;

fn required_path(var: &str) -> PathBuf {
    let path = std::env::var_os(var).unwrap_or_else(|| panic!("set {var}"));
    fs::canonicalize(&path).unwrap_or_else(|e| panic!("{var}={path:?}: {e}"))
}

fn exe(var: &str, fallback: &str) -> PathBuf {
    std::env::var_os(var).map_or_else(|| PathBuf::from(fallback), PathBuf::from)
}

fn run(mut command: Command) -> (Output, f64) {
    let start = Instant::now();
    let output = command
        .output()
        .unwrap_or_else(|e| panic!("cannot run {command:?}: {e}"));
    let wall_ms = start.elapsed().as_secs_f64() * 1e3;
    assert!(
        output.status.success(),
        "{command:?} exited {}\n{}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (output, wall_ms)
}

fn compile(openvaf: &Path, work: &Path, source: &Path, includes: &Path, output: &Path) -> PathBuf {
    let mut command = Command::new(openvaf);
    command
        .current_dir(work)
        .env("TMPDIR", work)
        .arg("-I")
        .arg(includes)
        .arg(source)
        .arg("-o")
        .arg(output);
    run(command);
    assert!(output.is_file(), "OpenVAF produced no {}", output.display());
    output.to_path_buf()
}

fn compile_bsim4(openvaf: &Path, work: &Path, source: &Path) -> PathBuf {
    // Foundry bins can have signed base coefficients. In native BSIM4 the checks
    // are on the effective parameters, after combining the L/W/cross terms.
    let src = fs::read_to_string(source).unwrap();
    assert!(
        src.contains("module bsim4va("),
        "expected VA-Models bsim4.va"
    );
    let mut prepared = String::new();
    for line in src.lines() {
        let line = if line.starts_with("`define MPR") && line.contains("parameter real") {
            line.split_once("nam=def")
                .filter(|(_, suffix)| suffix.contains("from") || suffix.contains("exclude"))
                .map_or_else(
                    || line.to_string(),
                    |(prefix, _)| format!("{prefix}nam=def ;"),
                )
        } else {
            line.to_string()
        };
        writeln!(prepared, "{line}").unwrap();
    }
    let path = work.join("bsim4-foundry.va");
    fs::write(&path, prepared).unwrap();
    compile(
        openvaf,
        work,
        &path,
        source.parent().unwrap(),
        &work.join("bsim4.osdi"),
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Process {
    Ihp,
    Sky,
    Gf,
}

struct Pdk {
    process: Process,
    root: PathBuf,
    libraries: Vec<PathBuf>,
    vdd: f64,
    length_um: f64,
    n_width_um: f64,
    p_width_um: f64,
    time_scale: f64,
}

impl Pdk {
    fn name(&self) -> &'static str {
        match self.process {
            Process::Ihp => "ihp-sg13g2",
            Process::Sky => "sky130a",
            Process::Gf => "gf180mcud",
        }
    }

    fn header(&self, case: Fixture) -> String {
        let mut deck = format!("{} {}\n.options klu\n", self.name(), case.name());
        let root = self.root.display();
        match self.process {
            Process::Ihp => {
                writeln!(
                    deck,
                    ".lib '{root}/libs.tech/ngspice/models/cornerMOSlv.lib' mos_tt"
                )
                .unwrap();
                deck.push_str(".control\n");
                for library in &self.libraries {
                    writeln!(
                        deck,
                        "pre_osdi ./{}",
                        library.file_name().unwrap().to_string_lossy()
                    )
                    .unwrap();
                }
                deck.push_str(".endc\n");
            }
            Process::Sky => {
                writeln!(
                    deck,
                    ".lib '{root}/libs.tech/ngspice/sky130.lib.spice' tt\n.options scale=1u"
                )
                .unwrap();
            }
            Process::Gf => {
                writeln!(deck, ".include '{root}/libs.tech/ngspice/design.spice'").unwrap();
                writeln!(
                    deck,
                    ".lib '{root}/libs.tech/ngspice/sm141064.spice' typical"
                )
                .unwrap();
            }
        }
        writeln!(deck, "Vdd dd 0 {}", self.vdd).unwrap();
        deck
    }

    fn mos(&self, deck: &mut String, name: &str, nodes: [&str; 4], width: f64, pmos: bool) {
        let [d, g, s, b] = nodes;
        let polarity = if pmos { 'p' } else { 'n' };
        let length = self.length_um;
        match self.process {
            Process::Ihp => {
                writeln!(
                    deck,
                    "X{name} {d} {g} {s} {b} sg13_lv_{polarity}mos w={width}u l={length}u"
                )
                .unwrap();
            }
            Process::Sky => {
                writeln!(
                    deck,
                    "X{name} {d} {g} {s} {b} sky130_fd_pr__{polarity}fet_01v8 w={width} l={length}"
                )
                .unwrap();
            }
            Process::Gf => {
                writeln!(
                    deck,
                    "M{name} {d} {g} {s} {b} {polarity}fet_03v3 w={width}u l={length}u"
                )
                .unwrap();
            }
        }
    }

    fn inverter(&self, deck: &mut String, name: &str, input: &str, output: &str) {
        self.mos(
            deck,
            &format!("n{name}"),
            [output, input, "0", "0"],
            self.n_width_um,
            false,
        );
        self.mos(
            deck,
            &format!("p{name}"),
            [output, input, "dd", "dd"],
            self.p_width_um,
            true,
        );
    }

    fn ns(&self, units: f64) -> f64 {
        units * NS * self.time_scale
    }

    fn drive(&self, deck: &mut String, node: &str, edges: &[(f64, bool)]) {
        write!(deck, "V{node} {node} 0 PWL(0 0").unwrap();
        let mut prev = 0.0;
        for &(t, high) in edges {
            let next = if high { self.vdd } else { 0.0 };
            write!(
                deck,
                " {:.16e} {prev} {:.16e} {next}",
                self.ns(t),
                self.ns(t + 0.05)
            )
            .unwrap();
            prev = next;
        }
        deck.push_str(")\n");
    }

    fn make_deck(&self, case: Fixture) -> String {
        let mut deck = self.header(case);
        match case {
            Fixture::Dc => {
                deck.push_str("Vin in 0 0\nVdn dn dd 0\nVdp dp 0 0\n");
                self.mos(
                    &mut deck,
                    "ivn",
                    ["dn", "in", "0", "0"],
                    self.n_width_um,
                    false,
                );
                self.mos(
                    &mut deck,
                    "ivp",
                    ["dp", "in", "dd", "dd"],
                    self.p_width_um,
                    true,
                );
                self.inverter(&mut deck, "vtc", "in", "out");
                if self.process == Process::Ihp {
                    deck.push_str(
                        "Vrf rf dd 0\nXrf rf in 0 0 sg13_lv_nmos w=1u l=0.13u rfmode=1\n",
                    );
                }
                writeln!(deck, ".dc Vin 0 {} {:.16e}", self.vdd, self.vdd / 120.0).unwrap();
                deck.push_str(".save v(in) v(out) i(vdn) i(vdp)\n");
                if self.process == Process::Ihp {
                    deck.push_str(".save i(vrf)\n");
                }
            }
            Fixture::Chain(_) | Fixture::NqsInverter => {
                let (n, nqs) = match case {
                    Fixture::Chain(n) => (n, false),
                    _ => (1, true),
                };
                let vdd = self.vdd;
                let scale = self.time_scale;
                writeln!(
                    deck,
                    "Vin in 0 PULSE(0 {vdd} {scale}n {}p {}p {}n {}n)",
                    50.0 * scale,
                    50.0 * scale,
                    2.0 * scale,
                    5.0 * scale
                )
                .unwrap();
                for i in 0..n {
                    let input = if i == 0 { "in".into() } else { format!("x{i}") };
                    let output = if i + 1 == n {
                        "out".into()
                    } else {
                        format!("x{}", i + 1)
                    };
                    if nqs {
                        writeln!(deck, ".options method=gear").unwrap();
                        for (polarity, supply, width) in
                            [('n', "0", self.n_width_um), ('p', "dd", self.p_width_um)]
                        {
                            writeln!(deck, "X{polarity} {output} {input} {supply} {supply} sg13_lv_{polarity}mos w={width}u l={}u rfmode=1", self.length_um).unwrap();
                        }
                    } else {
                        self.inverter(&mut deck, &i.to_string(), &input, &output);
                    }
                    writeln!(deck, "C{i} {output} 0 {}f", if i + 1 == n { 10 } else { 2 }).unwrap();
                }
                self.tran(&mut deck, if nqs { 1.0 } else { 2.0 }, 10.0);
                deck.push_str(".save v(in) v(out) i(vdd)\n");
            }
            Fixture::Ring(n) => {
                for i in 0..n {
                    let input = format!("n{i}");
                    let output = format!("n{}", (i + 1) % n);
                    self.inverter(&mut deck, &i.to_string(), &input, &output);
                    let initial = if i % 2 == 0 { self.vdd } else { 0.0 };
                    writeln!(deck, "C{i} {input} 0 2f\n.ic v({input})={initial}").unwrap();
                }
                self.tran(&mut deck, 2.0, 5.0);
                deck.push_str(".save v(n0) i(vdd)\n");
            }
            Fixture::Sram(bits) => self.sram(&mut deck, bits),
        }
        deck.push_str(".end\n");
        deck
    }

    fn tran(&self, deck: &mut String, step_ps: f64, stop_ns: f64) {
        let step = self.time_scale * step_ps;
        writeln!(deck, ".tran {step}p {:.16e} 0 {step}p", self.ns(stop_ns)).unwrap();
    }

    fn sram(&self, deck: &mut String, bits: usize) {
        self.drive(
            deck,
            "wl",
            &[
                (1.0, true),
                (2.6, false),
                (4.5, true),
                (6.2, false),
                (8.5, true),
                (9.8, false),
                (11.5, true),
                (13.2, false),
            ],
        );
        self.drive(
            deck,
            "pre",
            &[
                (0.5, true),
                (3.0, false),
                (3.8, true),
                (7.0, false),
                (8.0, true),
                (10.5, false),
                (10.8, true),
                (14.0, false),
            ],
        );
        self.drive(deck, "wr0", &[(4.0, true), (6.6, false)]);
        self.drive(deck, "wr1", &[(11.0, true), (13.6, false)]);

        for k in 0..bits {
            let [q, qb, bl, blb] = ["q", "qb", "bl", "blb"].map(|prefix| format!("{prefix}{k}"));
            self.inverter(deck, &format!("a{k}"), &qb, &q);
            self.inverter(deck, &format!("b{k}"), &q, &qb);
            for (side, bitline, node, write) in [("l", &bl, &q, "wr0"), ("r", &blb, &qb, "wr1")] {
                self.mos(
                    deck,
                    &format!("a{side}{k}"),
                    [bitline, "wl", node, "0"],
                    self.n_width_um * 0.78,
                    false,
                );
                self.mos(
                    deck,
                    &format!("p{side}{k}"),
                    [bitline, "pre", "dd", "dd"],
                    self.p_width_um,
                    true,
                );
                self.mos(
                    deck,
                    &format!("w{side}{k}"),
                    [bitline, write, "0", "0"],
                    self.n_width_um * 2.0,
                    false,
                );
                writeln!(deck, "C{bitline} {bitline} 0 60f\nC{node} {node} 0 2f").unwrap();
            }
            writeln!(
                deck,
                ".ic v({q})={} v({qb})=0\n.save v({q}) v({qb}) v({bl}) v({blb})",
                self.vdd
            )
            .unwrap();
        }
        self.tran(deck, if bits == 1 { 2.0 } else { 4.0 }, 16.0);
        deck.push_str(".save v(wl) i(vdd)\n");
    }
}

#[derive(Clone, Copy)]
enum Fixture {
    Dc,
    Chain(usize),
    NqsInverter,
    Ring(usize),
    Sram(usize),
}

impl Fixture {
    fn name(self) -> String {
        match self {
            Self::Dc => "dc-iv".into(),
            Self::Chain(1) => "loaded-inverter".into(),
            Self::Chain(n) => format!("critical-path-{n}"),
            Self::NqsInverter => "loaded-inverter-nqs".into(),
            Self::Ring(n) => format!("ring-{n}"),
            Self::Sram(n) => format!("sram-{n}"),
        }
    }

    fn benchmark(self) -> bool {
        matches!(self, Self::Sram(64))
    }
}

fn column<'a>(plot: &'a Plot, key: &str) -> &'a [f64] {
    plot.col(key)
        .unwrap_or_else(|| panic!("rawfile is missing {key}"))
}

fn value_at(t: &[f64], y: &[f64], at: f64) -> f64 {
    let i = t.partition_point(|v| *v <= at).clamp(1, t.len() - 1);
    let s = ((at - t[i - 1]) / (t[i] - t[i - 1])).clamp(0.0, 1.0);
    y[i - 1] + s * (y[i] - y[i - 1])
}

fn crossings<'a>(
    time: &'a [f64],
    signal: &'a [f64],
    threshold: f64,
    rising: bool,
) -> impl Iterator<Item = f64> + 'a {
    time.windows(2)
        .zip(signal.windows(2))
        .filter_map(move |(t, v)| {
            let crossed = if rising {
                v[0] < threshold && v[1] >= threshold
            } else {
                v[0] > threshold && v[1] <= threshold
            };
            crossed.then(|| t[0] + (t[1] - t[0]) * (threshold - v[0]) / (v[1] - v[0]))
        })
}

fn crossing(time: &[f64], signal: &[f64], threshold: f64, after: f64, rising: bool) -> f64 {
    crossings(time, signal, threshold, rising)
        .find(|t| *t >= after)
        .unwrap_or_else(|| {
            panic!("no crossing of {threshold:e} V after {after:e} s, rising={rising}")
        })
}

fn energy(plot: &Plot, vdd: f64, start: f64, end: f64) -> f64 {
    let time = column(plot, "time");
    let current = column(plot, "i(vdd)");
    let mut previous = (start, value_at(time, current, start));
    let mut charge = 0.0;
    for (&t, &i) in time
        .iter()
        .zip(current)
        .filter(|(t, _)| **t > start && **t < end)
    {
        charge += (t - previous.0) * (i + previous.1) / 2.0;
        previous = (t, i);
    }
    charge += (end - previous.0) * (value_at(time, current, end) + previous.1) / 2.0;
    -vdd * charge
}

fn measure(pdk: &Pdk, case: Fixture, plot: &Plot) -> BTreeMap<&'static str, f64> {
    let ns = |t| pdk.ns(t);
    let rail = pdk.vdd;
    let mid = rail / 2.0;
    let t = column(plot, "time");
    assert!(t.len() > 2 && t.windows(2).all(|p| p[0] < p[1]));
    match case {
        Fixture::Chain(_) | Fixture::NqsInverter => {
            let input = column(plot, "v(in)");
            let output = column(plot, "v(out)");
            let in_rise = crossing(t, input, mid, ns(0.8), true);
            let in_fall = crossing(t, input, mid, in_rise, false);
            let out_fall = crossing(t, output, mid, in_rise, false);
            let out_rise = crossing(t, output, mid, in_fall, true);
            let rise_at = |fraction| crossing(t, output, rail * fraction, in_fall, true);
            let fall_at = |fraction| crossing(t, output, rail * fraction, in_rise, false);
            BTreeMap::from([
                ("tpd_hl_s", out_fall - in_rise),
                ("tpd_lh_s", out_rise - in_fall),
                ("slew_hl_s", fall_at(0.2) - fall_at(0.8)),
                ("slew_lh_s", rise_at(0.8) - rise_at(0.2)),
                ("e_sw_j", energy(plot, rail, ns(5.0), ns(10.0))),
            ])
        }
        Fixture::Ring(stages) => {
            let output = column(plot, "v(n0)");
            let edges: Vec<_> = crossings(t, output, mid, true).collect();
            assert!(edges.len() >= 3, "{} ring did not start", pdk.name());
            assert!(
                output.iter().any(|v| *v > rail * 0.9) && output.iter().any(|v| *v < rail * 0.1)
            );
            let (start, end) = (edges[edges.len() - 2], edges[edges.len() - 1]);
            BTreeMap::from([
                ("tpd_per_stage_s", (end - start) / (2 * stages) as f64),
                ("e_sw_j", energy(plot, rail, start, end)),
            ])
        }
        Fixture::Sram(bits) => {
            for bit in 0..bits {
                let q = column(plot, &format!("v(q{bit})"));
                let qb = column(plot, &format!("v(qb{bit})"));
                for (time, high) in [
                    (0.25, true),
                    (2.4, true),
                    (7.8, false),
                    (9.5, false),
                    (15.8, true),
                ] {
                    let (high_node, low_node) = if high { (q, qb) } else { (qb, q) };
                    assert!(
                        value_at(t, high_node, ns(time)) > rail * 0.9,
                        "{} SRAM bit {bit} high at {time} ns",
                        pdk.name()
                    );
                    assert!(
                        value_at(t, low_node, ns(time)) < rail * 0.1,
                        "{} SRAM bit {bit} low at {time} ns",
                        pdk.name()
                    );
                }
            }
            let wl = column(plot, "v(wl)");
            let q = column(plot, "v(q0)");
            let bl = column(plot, "v(bl0)");
            let blb = column(plot, "v(blb0)");
            let wl_rise = |at| crossing(t, wl, mid, ns(at), true);
            BTreeMap::from([
                (
                    "tpd_read_one_s",
                    crossing(t, blb, 0.8 * rail, wl_rise(0.8), false) - wl_rise(0.8),
                ),
                (
                    "tpd_write_zero_s",
                    crossing(t, q, mid, wl_rise(4.3), false) - wl_rise(4.3),
                ),
                (
                    "tpd_read_zero_s",
                    crossing(t, bl, 0.8 * rail, wl_rise(8.3), false) - wl_rise(8.3),
                ),
                (
                    "tpd_write_one_s",
                    crossing(t, q, mid, wl_rise(11.3), true) - wl_rise(11.3),
                ),
                ("e_sw_j", energy(plot, rail, 0.0, ns(16.0))),
            ])
        }
        Fixture::Dc => unreachable!(),
    }
}

#[derive(Serialize)]
struct Metric {
    name: &'static str,
    rustspice: f64,
    ngspice: f64,
    relative_error_pct: f64,
}

#[derive(Serialize)]
struct Timing {
    rustspice_analysis_ms: f64,
    ngspice_analysis_ms: f64,
    analysis_speedup: f64,
    rustspice_wall_ms: f64,
    ngspice_wall_ms: f64,
    wall_speedup: f64,
}

#[derive(Serialize)]
struct ResultRow {
    pdk: &'static str,
    fixture: String,
    metrics: Vec<Metric>,
    timing: Timing,
    bit_exact: bool,
}

struct SimulatorRun {
    plot: Plot,
    analysis_ms: f64,
    wall_ms: f64,
}

struct Runner<'a> {
    work: &'a Path,
    ngspice: &'a Path,
}

impl Runner<'_> {
    fn simulate(
        &self,
        pdk: &Pdk,
        stem: &str,
        deck: &Path,
        oracle: bool,
        tran: bool,
    ) -> SimulatorRun {
        let raw = self.work.join(format!("{stem}.raw"));
        let stats = self.work.join(format!("{stem}.json"));
        let mut cmd = if oracle {
            let mut cmd = Command::new(self.ngspice);
            cmd.args(["-n", "-b", "-r"]).arg(&raw).arg(deck);
            for (key, _) in std::env::vars_os() {
                if key.to_string_lossy().starts_with("SPICE_") {
                    cmd.env_remove(key);
                }
            }
            cmd.env_remove("NGSPICE_OSDI_DIR");
            cmd
        } else {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_rustspice"));
            cmd.arg("run")
                .arg(deck)
                .arg("--raw")
                .arg(&raw)
                .arg("--stats")
                .arg(&stats);
            if tran {
                cmd.args(["--internal-points", "--osdi-time-invariant"]);
            }
            if pdk.process != Process::Ihp {
                cmd.arg("--osdi").arg(&pdk.libraries[0]);
            }
            cmd
        };
        cmd.current_dir(self.work)
            .env("OMP_NUM_THREADS", BENCH_THREADS)
            .env("RAYON_NUM_THREADS", BENCH_THREADS);
        let (output, wall_ms) = run(cmd);
        let stdout = String::from_utf8_lossy(&output.stdout);
        fs::write(
            self.work.join(format!("{stem}.log")),
            [&output.stdout[..], &output.stderr[..]].concat(),
        )
        .unwrap();
        let analysis_ms = if oracle {
            assert!(
                stdout.contains("Using KLU as Direct Linear Solver"),
                "{stdout}"
            );
            1e3 * stdout
                .lines()
                .find_map(|line| line.trim().strip_prefix("Total analysis time (seconds) = "))
                .unwrap_or_else(|| panic!("missing ngspice analysis time in {stdout}"))
                .trim()
                .parse::<f64>()
                .unwrap()
        } else {
            let stats: serde_json::Value =
                serde_json::from_slice(&fs::read(stats).unwrap()).unwrap();
            stats["analysis_us"].as_f64().unwrap() / 1e3
        };
        assert!(analysis_ms.is_finite() && analysis_ms > 0.0);
        let plots = read_file(&raw).unwrap_or_else(|e| panic!("{}: {e}", raw.display()));
        let kind = if tran { PlotKind::Tran } else { PlotKind::Dc };
        assert_eq!(plots.len(), 1, "{stem}");
        let plot = plots.into_iter().next().unwrap();
        assert_eq!(plot.kind(), Some(kind), "{stem}");
        assert!(plot.cols.iter().flatten().all(|v| v.is_finite()), "{stem}");
        SimulatorRun {
            plot,
            analysis_ms,
            wall_ms,
        }
    }

    fn qualify(&self, pdk: &Pdk, case: Fixture) -> ResultRow {
        let fixture = case.name();
        let name = format!("{}-{fixture}", pdk.name());
        let deck = self.work.join(format!("{name}.sp"));
        fs::write(&deck, pdk.make_deck(case)).unwrap();
        let tran = !matches!(case, Fixture::Dc);
        let run = |sample, oracle| {
            let side = if oracle { "ng" } else { "rs" };
            self.simulate(pdk, &format!("{name}-{side}-{sample}"), &deck, oracle, tran)
        };
        let ng = run(0, true);
        let rs = run(0, false);
        let mut bit_exact = true;
        let mut ng_time = vec![(ng.analysis_ms, ng.wall_ms)];
        let mut rs_time = vec![(rs.analysis_ms, rs.wall_ms)];
        let repeats = if case.benchmark() { BENCH_SAMPLES } else { 2 };
        for sample in 1..repeats {
            let rs_next = run(sample, false);
            bit_exact &= same_bits(&rs.plot, &rs_next.plot);
            rs_time.push((rs_next.analysis_ms, rs_next.wall_ms));
            if case.benchmark() {
                let ng_next = run(sample, true);
                ng_time.push((ng_next.analysis_ms, ng_next.wall_ms));
            }
        }
        let metrics = if tran {
            let measured = measure(pdk, case, &rs.plot);
            measure(pdk, case, &ng.plot)
                .into_iter()
                .map(|(name, reference)| {
                    let actual = measured[name];
                    assert!(
                        reference > 0.0 && actual > 0.0,
                        "{name} {actual} vs {reference} on {deck:?}"
                    );
                    Metric {
                        name,
                        rustspice: actual,
                        ngspice: reference,
                        relative_error_pct: 100.0 * (actual - reference).abs() / reference,
                    }
                })
                .collect()
        } else {
            dc_errors(pdk, &rs.plot, &ng.plot)
        };
        let (rustspice_analysis_ms, rustspice_wall_ms) = median_times(&rs_time);
        let (ngspice_analysis_ms, ngspice_wall_ms) = median_times(&ng_time);
        ResultRow {
            pdk: pdk.name(),
            fixture,
            metrics,
            timing: Timing {
                rustspice_analysis_ms,
                ngspice_analysis_ms,
                analysis_speedup: ngspice_analysis_ms / rustspice_analysis_ms,
                rustspice_wall_ms,
                ngspice_wall_ms,
                wall_speedup: ngspice_wall_ms / rustspice_wall_ms,
            },
            bit_exact,
        }
    }
}

fn same_bits(a: &Plot, b: &Plot) -> bool {
    a.vars == b.vars
        && a.npoints == b.npoints
        && a.cols.iter().flatten().map(|v| v.to_bits()).eq(b
            .cols
            .iter()
            .flatten()
            .map(|v| v.to_bits()))
}

fn dc_errors(pdk: &Pdk, rs: &Plot, ng: &Plot) -> Vec<Metric> {
    let a = column(rs, "v(v-sweep)");
    let b = column(ng, "v(v-sweep)");
    assert_eq!(a.len(), 121);
    assert_eq!(a.len(), b.len());
    assert!(a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-12));
    let mut vectors = vec!["i(vdn)", "i(vdp)", "v(out)"];
    if pdk.process == Process::Ihp {
        vectors.push("i(vrf)");
    }
    vectors
        .into_iter()
        .map(|key| {
            let actual = column(rs, key);
            let expected = column(ng, key);
            let reference_peak = expected.iter().map(|y| y.abs()).fold(0.0, f64::max);
            assert!(reference_peak > 0.0, "{key}");
            let actual_peak = actual.iter().map(|y| y.abs()).fold(0.0, f64::max);
            let max_error = actual
                .iter()
                .zip(expected)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0, f64::max);
            Metric {
                name: key,
                rustspice: actual_peak,
                ngspice: reference_peak,
                relative_error_pct: 100.0 * max_error / reference_peak,
            }
        })
        .collect()
}

fn median_times(times: &[(f64, f64)]) -> (f64, f64) {
    let median = |mut t: Vec<f64>| {
        t.sort_by(f64::total_cmp);
        let mid = t.len() / 2;
        (t[mid] + t[(t.len() - 1) / 2]) / 2.0
    };
    (
        median(times.iter().map(|t| t.0).collect()),
        median(times.iter().map(|t| t.1).collect()),
    )
}

#[test]
#[ignore = "requires installed foundry PDKs, OpenVAF-reloaded, and live ngspice-47 with KLU"]
fn live_foundry_osdi_qualification() {
    let work = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../.work/foundry-qualification")
        .join(std::process::id().to_string());
    fs::create_dir_all(&work).unwrap();
    let work = fs::canonicalize(work).unwrap();
    let ngspice = exe("RUSTSPICE_NGSPICE", "ngspice");
    let openvaf = exe("RUSTSPICE_OPENVAF", "openvaf-r");
    let (version, _) = run({
        let mut cmd = Command::new(&ngspice);
        cmd.arg("--version");
        cmd
    });
    let version = String::from_utf8(version.stdout).unwrap();
    assert!(
        version.contains("ngspice-47") && version.contains("KLU"),
        "{version}"
    );

    let ihp = required_path("RUSTSPICE_IHP_PDK");
    let psp_sources = ihp.join("libs.tech/verilog-a/psp103");
    let psp = ["psp103", "psp103_nqs"].map(|name| {
        compile(
            &openvaf,
            &work,
            &psp_sources.join(format!("{name}.va")),
            &psp_sources,
            &work.join(format!("{name}.osdi")),
        )
    });
    let bsim4 = compile_bsim4(&openvaf, &work, &required_path("RUSTSPICE_BSIM4_VA"));
    let pdks = [
        Pdk {
            process: Process::Ihp,
            root: ihp,
            libraries: psp.to_vec(),
            vdd: 1.2,
            length_um: 0.13,
            n_width_um: 1.0,
            p_width_um: 2.0,
            time_scale: 1.0,
        },
        Pdk {
            process: Process::Sky,
            root: required_path("RUSTSPICE_SKY130_PDK"),
            libraries: vec![bsim4.clone()],
            vdd: 1.8,
            length_um: 0.15,
            n_width_um: 0.65,
            p_width_um: 1.2,
            time_scale: 2.0,
        },
        Pdk {
            process: Process::Gf,
            root: required_path("RUSTSPICE_GF180_PDK"),
            libraries: vec![bsim4],
            vdd: 3.3,
            length_um: 0.28,
            n_width_um: 0.8,
            p_width_um: 1.6,
            time_scale: 2.5,
        },
    ];
    let fixtures = [
        Fixture::Dc,
        Fixture::Chain(1),
        Fixture::NqsInverter,
        Fixture::Chain(21),
        Fixture::Ring(5),
        Fixture::Ring(11),
        Fixture::Sram(1),
        Fixture::Sram(64),
    ];
    let runner = Runner {
        work: &work,
        ngspice: &ngspice,
    };
    let mut rows = Vec::new();
    let mut failures = Vec::new();
    for pdk in &pdks {
        for case in fixtures {
            if matches!(case, Fixture::NqsInverter) && pdk.process != Process::Ihp {
                continue;
            }
            let row = runner.qualify(pdk, case);
            eprintln!(
                "{} {} {:.6}x (analysis) {:?}",
                pdk.name(),
                row.fixture,
                row.timing.analysis_speedup,
                row.metrics
                    .iter()
                    .map(|m| (m.name, m.relative_error_pct))
                    .collect::<Vec<_>>()
            );
            for m in &row.metrics {
                if m.relative_error_pct > MAX_ERROR_PCT {
                    failures.push(format!(
                        "{} {} {} {:.9}%",
                        row.pdk, row.fixture, m.name, m.relative_error_pct
                    ));
                }
            }
            if !row.bit_exact {
                failures.push(format!(
                    "{} {} changed bits on repeat",
                    row.pdk, row.fixture
                ));
            }
            // The throughput gate compares the same compact-model implementation.
            if pdk.process == Process::Ihp
                && case.benchmark()
                && row.timing.analysis_speedup < MIN_SPEEDUP
            {
                failures.push(format!(
                    "{} {} speedup {:.9}x",
                    row.pdk, row.fixture, row.timing.analysis_speedup
                ));
            }
            rows.push(row);
        }
    }
    let report = work.join("report.json");
    fs::write(
        &report,
        serde_json::to_string_pretty(&serde_json::json!({
            "schema_version": "rusteda.v1",
            "qualification": "g18-foundry-osdi",
            "ngspice": "ngspice-47 KLU",
            "rustspice_rayon_threads": BENCH_THREADS.parse::<u32>().unwrap(),
            "rustspice_osdi_time_invariant": true,
            "benchmark_samples": BENCH_SAMPLES,
            "max_relative_error_pct": MAX_ERROR_PCT,
            "performance_gate": {
                "pdk": "ihp-sg13g2",
                "fixture": "sram-64",
                "min_analysis_speedup": MIN_SPEEDUP,
            },
            "results": rows,
            "failures": failures,
        }))
        .unwrap(),
    )
    .unwrap();
    eprintln!("Qualification report {}", report.display());
    assert!(failures.is_empty(), "G18 failed:\n{}", failures.join("\n"));
}
