//! Command-line interface (`rustspice`) and automated `ngspice` head-to-head verification
//! and performance benchmark runner.

mod bench;
mod raw_out;

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use clap::{Parser, Subcommand};
use rustspice_backend_cpu::CpuSimdBackend;
use rustspice_backend_cuda_simt::CudaSimtBackend;
use rustspice_backend_cuda_tile::{CudaTileBackend, TileShape};
use rustspice_backend_metal::MetalUmaBackend;
use rustspice_backend_wasm::WasmWebGpuBackend;
use rustspice_core::{AnalysisCmd, ComputeBackend, Diagnostic, ResourceLimits, Severity};
use rustspice_ir::{
    build_diode_ir, build_mosfet_ekv_ir, build_mosfet_level1_ir, emit_cuda_ptx_kernel,
    emit_cuda_tile_kernel, emit_msl_df64_kernel, emit_rust_scalar_fn, emit_wgsl_df64_kernel,
};
use rustspice_solver::{DiscardRows, ParameterGradSpec, Simulator, TranSpec};

#[derive(Parser, Debug)]
#[command(
    name = "rustspice",
    version,
    about = "Next-Generation Heterogeneous Differentiable SPICE Circuit Simulator"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Run a SPICE netlist simulation (`.op`, `.dc`, `.tran`)
    Run {
        /// Path to the input SPICE `.sp` / `.cir` netlist file
        netlist: PathBuf,
        /// Hardware execution backend (`cpu`, `metal`, `cuda-tile`, `cuda-simt`, `wasm`)
        #[arg(long, default_value = "cpu")]
        backend: String,
        /// Pre-load one or more OpenVAF-compiled `.osdi` compact model shared libraries (repeatable)
        #[arg(long = "osdi")]
        osdi: Vec<PathBuf>,
        /// Reuse transient linearizations for smooth OSDI models with no explicit time dependence
        #[arg(long)]
        osdi_time_invariant: bool,
        /// Write an ngspice-compatible binary rawfile (one plot per analysis, in execution order)
        #[arg(long)]
        raw: Option<PathBuf>,
        /// Write a JSON timing/status summary (unavailable numbers are null)
        #[arg(long)]
        stats: Option<PathBuf>,
        /// `.tran`: also write every accepted internal step between two `k * tstep` rows (as ngspice does without
        /// `.options interp`), so that edges shorter than `tstep` are resolved
        #[arg(long)]
        internal_points: bool,
        /// Refuse the deck (exit 1) when the reader had to ignore, approximate or re-interpret anything
        #[arg(long)]
        strict: bool,
        /// Maximum stored `.dc` / `.tran` points per analysis [default: 50000000]
        #[arg(long)]
        max_points: Option<u64>,
        /// Maximum MiB of the result of one analysis, rows x unknowns x 8 bytes (held in memory for `.dc`, streamed to
        /// the rawfile for `.tran`) [default: 1024]
        #[arg(long)]
        max_result_mib: Option<u64>,
        /// Maximum `.subckt` instantiation depth [default: 1000]
        #[arg(long)]
        max_subckt_depth: Option<usize>,
        /// Maximum cards visited while flattening subcircuits [default: 2000000]
        #[arg(long)]
        max_expanded_cards: Option<usize>,
        /// Maximum MiB of flattened netlist text [default: 256]
        #[arg(long)]
        max_expanded_mib: Option<usize>,
    },
    /// Compute Discrete Adjoint parameter sensitivities at the DC operating point
    Adjoint {
        /// Path to the input SPICE netlist file
        netlist: PathBuf,
        /// Target node name whose voltage sensitivity dV(node)/d(theta) is computed
        #[arg(long)]
        target_node: String,
    },
    /// Emit auto-differentiated CSE-optimized device kernel code for a target backend
    Codegen {
        /// Device model (`diode`, `mosfet-l1`, `mosfet-ekv`)
        #[arg(long, default_value = "mosfet-l1")]
        model: String,
        /// Target codegen language (`msl`, `wgsl`, `cuda-tile`, `cuda-ptx`, `rust`)
        #[arg(long, default_value = "msl")]
        target: String,
    },
    /// Run the differential capability / accuracy / robustness / performance suite against local `ngspice`
    BenchSuite(bench::SuiteArgs),
    /// Run the six legacy head-to-head benchmarks against local `ngspice` (interleaved subprocess timing, tight references)
    BenchNgspice(bench::legacy::LegacyArgs),
    /// Time batched DC operating points on the CPU batch API, the batch kernel's CPU build and a CUDA GPU
    BenchBatch(bench::batch_gpu::BatchArgs),
    /// Benchmark ETH Zurich Ozaki-II FP64 DGEMM & Complex 3M ZGEMM emulation on Apple Metal GPU vs CPU FP64
    BenchOzaki {
        /// Repetitions per matrix size (median reported)
        #[arg(long, default_value_t = 5)]
        reps: usize,
    },
}

fn select_backend(name: &str) -> Result<Arc<dyn ComputeBackend>, String> {
    match name.to_ascii_lowercase().as_str() {
        "cpu" | "cpu-simd" => Ok(Arc::new(CpuSimdBackend::new())),
        "metal" => Ok(Arc::new(MetalUmaBackend::new())),
        "cuda-tile" => Ok(Arc::new(CudaTileBackend::new(TileShape::default()))),
        "cuda-simt" => Ok(Arc::new(CudaSimtBackend::new())),
        "wasm" => Ok(Arc::new(WasmWebGpuBackend::default())),
        other => Err(format!(
            "unknown backend `{other}` (expected one of: cpu, metal, cuda-tile, cuda-simt, wasm)"
        )),
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Run {
            netlist,
            backend,
            osdi,
            osdi_time_invariant,
            raw,
            stats,
            internal_points,
            strict,
            max_points,
            max_result_mib,
            max_subckt_depth,
            max_expanded_cards,
            max_expanded_mib,
        } => {
            if osdi_time_invariant {
                // Participate in the OSDI batches on the simulation thread.
                // A short Newton iteration should not wait for a separate
                // dispatcher before it can start evaluating its devices.
                rayon::ThreadPoolBuilder::new()
                    .use_current_thread()
                    .build_global()?;
            }
            let mut limits = ResourceLimits::default();
            if let Some(v) = max_points {
                limits.max_points = v;
            }
            if let Some(v) = max_result_mib {
                limits.max_result_bytes = v.saturating_mul(1 << 20);
            }
            if let Some(v) = max_subckt_depth {
                limits.max_subckt_depth = v;
            }
            if let Some(v) = max_expanded_cards {
                limits.max_expanded_cards = v;
            }
            if let Some(v) = max_expanded_mib {
                limits.max_expanded_bytes = v.saturating_mul(1 << 20);
            }
            if let Err(e) = run_deck(
                &netlist,
                &backend,
                &osdi,
                osdi_time_invariant,
                raw.as_deref(),
                stats.as_deref(),
                internal_points,
                strict,
                &limits,
            ) {
                if e.downcast_ref::<RawWriteError>().is_some() {
                    // a harness-side I/O failure (full or read-only scratch disk) is not a simulator failure:
                    // the dedicated exit code lets `bench-suite` classify the case `unverified`, not `loud_error`
                    eprintln!("Error: {e}");
                    std::process::exit(bench::rustsim::HARNESS_IO_EXIT);
                }
                return Err(e);
            }
        }
        Commands::Adjoint {
            netlist,
            target_node,
        } => {
            let src = fs::read_to_string(&netlist)?;
            let mut sim = Simulator::from_spice(&src)?;
            report_diagnostics(&sim.netlist.diagnostics);
            let mut specs: Vec<ParameterGradSpec> = Vec::new();
            for rname in &sim.topology.soa.res_names {
                specs.push(ParameterGradSpec::new(rname.clone(), "r"));
            }
            for dname in &sim.topology.soa.diode_names {
                specs.push(ParameterGradSpec::new(dname.clone(), "is"));
            }
            for mname in &sim.topology.soa.mos_names {
                specs.push(ParameterGradSpec::new(mname.clone(), "w"));
                specs.push(ParameterGradSpec::new(mname.clone(), "vto"));
            }
            let t0 = Instant::now();
            let (_op, adj) = sim.run_dc_adjoint(&target_node, &specs)?;
            let adj_us = t0.elapsed().as_secs_f64() * 1e6;
            println!(
                "[Discrete Adjoint] Computed {} parameter sensitivities for V({target_node}) in {:.2} us:",
                adj.gradients.len(),
                adj_us
            );
            for (spec, &grad) in specs.iter().zip(adj.gradients.iter()) {
                println!(
                    "  dV({target_node})/d({}.{}) = {:.9e}",
                    spec.device_name, spec.param_name, grad
                );
            }
        }
        Commands::Codegen { model, target } => {
            let ir = match model.as_str() {
                "diode" => build_diode_ir(),
                "mosfet-l1" => build_mosfet_level1_ir(),
                "mosfet-ekv" => build_mosfet_ekv_ir(),
                other => {
                    return Err(format!(
                        "unknown device model `{other}` (expected one of: diode, mosfet-l1, mosfet-ekv)"
                    )
                    .into());
                }
            };
            let code = match target.as_str() {
                "msl" => emit_msl_df64_kernel(&ir),
                "wgsl" => emit_wgsl_df64_kernel(&ir),
                "cuda-tile" => emit_cuda_tile_kernel(&ir, 128),
                "cuda-ptx" => emit_cuda_ptx_kernel(&ir),
                "rust" => emit_rust_scalar_fn(&ir),
                other => {
                    return Err(format!(
                        "unknown codegen target `{other}` (expected one of: msl, wgsl, cuda-tile, cuda-ptx, rust)"
                    )
                    .into());
                }
            };
            println!("{code}");
        }
        Commands::BenchSuite(args) => {
            std::process::exit(bench::run_suite(args));
        }
        Commands::BenchNgspice(args) => {
            std::process::exit(bench::legacy::run(args));
        }
        Commands::BenchBatch(args) => {
            std::process::exit(bench::batch_gpu::run(args));
        }
        Commands::BenchOzaki { reps } => {
            run_bench_ozaki(reps)?;
        }
    }
    Ok(())
}

fn run_bench_ozaki(reps: usize) -> Result<(), Box<dyn std::error::Error>> {
    use rustspice_backend_metal::ozaki::{
        ldexp_f64, ozaki_dgemm_cpu, ozaki_zgemm_3m_with, rel_frobenius_err, ruiz_equilibrate,
        OzakiScheme,
    };

    let make_mat = |rows: usize, cols: usize, seed: u64, row_exp: bool| -> Vec<f64> {
        let mut s = seed;
        let mut out = vec![0.0_f64; rows * cols];
        for i in 0..rows {
            let e = if row_exp {
                ((i * 7) % 40) as i32 - 20
            } else {
                0
            };
            for j in 0..cols {
                s = s
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let u = ((s >> 11) as f64) * (1.0 / ((1u64 << 53) as f64));
                let v = 2.0 * u - 1.0;
                out[i * cols + j] = if row_exp {
                    ldexp_f64(v, e)
                } else {
                    let ej = ((j * 11) % 40) as i32 - 20;
                    ldexp_f64(v, ej)
                };
            }
        }
        out
    };

    let faer_dgemm = |a: &[f64],
                      b: &[f64],
                      m: usize,
                      n: usize,
                      k: usize,
                      par: faer::Parallelism|
     -> (Vec<f64>, f64) {
        let mut fa = faer::Mat::<f64>::zeros(m, k);
        let mut fb = faer::Mat::<f64>::zeros(k, n);
        let mut fc = faer::Mat::<f64>::zeros(m, n);
        for i in 0..m {
            for p in 0..k {
                fa[(i, p)] = a[i * k + p];
            }
        }
        for p in 0..k {
            for j in 0..n {
                fb[(p, j)] = b[p * n + j];
            }
        }
        // 1 warmup
        faer::linalg::matmul::matmul(fc.as_mut(), fa.as_ref(), fb.as_ref(), None, 1.0, par);
        let mut times = Vec::with_capacity(reps.max(1));
        for _ in 0..reps.max(1) {
            let t0 = Instant::now();
            faer::linalg::matmul::matmul(fc.as_mut(), fa.as_ref(), fb.as_ref(), None, 1.0, par);
            times.push(t0.elapsed().as_secs_f64() * 1e3);
        }
        times.sort_by(|x, y| x.total_cmp(y));
        let mut out = vec![0.0_f64; m * n];
        for i in 0..m {
            for j in 0..n {
                out[i * n + j] = fc[(i, j)];
            }
        }
        (out, times[times.len() / 2])
    };

    println!("=== ETH Zurich Ozaki-II (arXiv:2609.37693v1) FP64 Emulation Benchmark ===");
    println!("Protocol: ETH Table II (N(0,1)*2^e, e in [-20, 20)), reps={reps} median");
    println!();

    #[cfg(target_os = "macos")]
    {
        let gpu = rustspice_backend_metal::metal_gpu::MetalOzakiGpu::new()
            .map_err(|e| format!("Metal GPU init failed: {e}"))?;
        let ncpu = std::thread::available_parallelism()
            .map(|p| p.get())
            .unwrap_or(1);
        println!(
            "Hardware: {} (Metal UMA zero-copy, MPS FP16->FP32 + GPU U192->FP64 CRT) vs CPU {ncpu}T faer FP64",
            gpu.device_name()
        );
        println!(
            "{:<6} {:<8} {:>9} {:>9} {:>9} {:>9} {:>9} {:>9} {:>10} {:>10}",
            "n",
            "scheme",
            "CPU-1T",
            "CPU-NT",
            "GPU-tot",
            "Scale",
            "GPU-MM",
            "GPU-CRT",
            "GPU-GFL/s",
            "RelFrobErr"
        );
        println!("{}", "-".repeat(102));

        for &n in &[256usize, 512, 1024, 2048, 4096] {
            let a = make_mat(n, n, 0x100 + n as u64, true);
            let b = make_mat(n, n, 0x200 + n as u64, false);
            let flops = 2.0 * (n as f64).powi(3);

            let (c_ref, t_cpu_1t) = faer_dgemm(&a, &b, n, n, n, faer::Parallelism::None);
            let (_, t_cpu_nt) = faer_dgemm(&a, &b, n, n, n, faer::Parallelism::Rayon(0));

            let scheme = OzakiScheme::best_for_metal_k(n);
            let label = match scheme {
                OzakiScheme::MetalFp16Slab16 => "M16-16",
                OzakiScheme::MetalFp16ZeroSlab17 => "M16-17",
                OzakiScheme::MetalFp16ZeroSlab19 => "M16-19",
                _ => "other",
            };
            let (c_gpu, t_gpu) = gpu
                .dgemm_f64_steady(&a, &b, n, n, n, scheme, reps)
                .map_err(|e| format!("Metal Ozaki failed at n={n}: {e}"))?;
            let err = rel_frobenius_err(&c_gpu, &c_ref);
            let gpu_gflops = flops / (t_gpu.total_ms * 1e-3) / 1e9;
            let cpu_1t_gflops = flops / (t_cpu_1t * 1e-3) / 1e9;
            let cpu_nt_gflops = flops / (t_cpu_nt * 1e-3) / 1e9;
            println!(
                "{:<6} {:<8} {:>7.2}ms {:>7.2}ms {:>7.2}ms {:>7.2}ms {:>7.2}ms {:>7.2}ms {:>9.1} {:>10.2e}  (1T={:.1}, NT={:.1}, vs1T={:.2}x, vsNT={:.2}x)",
                n,
                label,
                t_cpu_1t,
                t_cpu_nt,
                t_gpu.total_ms,
                t_gpu.scale_reduce_ms,
                t_gpu.gemm_ms,
                t_gpu.crt_reconstruct_ms,
                gpu_gflops,
                err,
                cpu_1t_gflops,
                cpu_nt_gflops,
                t_cpu_1t / t_gpu.total_ms,
                t_cpu_nt / t_gpu.total_ms,
            );
        }

        // Complex 3M ZGEMM test at n = 1024 (e.g. batched multi-port .ac Schur panel)
        println!();
        let nc = 1024usize;
        let ar = make_mat(nc, nc, 11, true);
        let ai = make_mat(nc, nc, 12, true);
        let br = make_mat(nc, nc, 13, false);
        let bi = make_mat(nc, nc, 14, false);
        let (zr, zi, tz) = ozaki_zgemm_3m_with(&ar, &ai, &br, &bi, nc, nc, nc, |x, y, m, n, k| {
            gpu.dgemm_f64_steady(x, y, m, n, k, OzakiScheme::MetalFp16Slab16, 3)
                .expect("Metal 3M ZGEMM")
        });
        let (p1, t_r1) = faer_dgemm(&ar, &br, nc, nc, nc, faer::Parallelism::Rayon(0));
        let (p2, _) = faer_dgemm(&ai, &bi, nc, nc, nc, faer::Parallelism::Rayon(0));
        let (p3, _) = faer_dgemm(&ar, &bi, nc, nc, nc, faer::Parallelism::Rayon(0));
        let (p4, _) = faer_dgemm(&ai, &br, nc, nc, nc, faer::Parallelism::Rayon(0));
        let ref_re: Vec<f64> = p1.iter().zip(&p2).map(|(x, y)| x - y).collect();
        let ref_im: Vec<f64> = p3.iter().zip(&p4).map(|(x, y)| x + y).collect();
        let err_re = rel_frobenius_err(&zr, &ref_re);
        let err_im = rel_frobenius_err(&zi, &ref_im);
        let zflops = 8.0 * (nc as f64).powi(3);
        println!(
            "Complex 3M ZGEMM (n={nc}, 3x16=48 Metal GEMMs vs 4x native): GPU {:.2} ms ({:.1} eff FP64 GFLOP/s), CPU-NT ~{:.2} ms | err_re={:.2e}, err_im={:.2e}",
            tz.total_ms,
            zflops / (tz.total_ms * 1e-3) / 1e9,
            4.0 * t_r1,
            err_re,
            err_im
        );
    }

    // SPICE 10^8 intra-row dynamic-range skew experiment (ETH Section VIII-E)
    println!();
    println!("=== SPICE Skewed-Row Conditioning Study (10^8 intra-row ratio, n=64) ===");
    let ns = 64usize;
    let mut a_sk = make_mat(ns, ns, 777, false);
    let mut b_sk = make_mat(ns, ns, 888, false);
    for i in 0..ns {
        for p in 0..16 {
            a_sk[i * ns + p] *= 1e4;
            b_sk[p * ns + i] *= 1e-4;
        }
        for p in 16..ns {
            a_sk[i * ns + p] *= 1e-4;
            b_sk[p * ns + i] *= 1e4;
        }
    }
    let (c_sk_ref, _) = faer_dgemm(&a_sk, &b_sk, ns, ns, ns, faer::Parallelism::None);
    let (c_plain, _) = ozaki_dgemm_cpu(&a_sk, &b_sk, ns, ns, ns, OzakiScheme::Int8Eth16);
    let (c_wide, _) = ozaki_dgemm_cpu(&a_sk, &b_sk, ns, ns, ns, OzakiScheme::Int8SpiceWidened20);
    let (dr, dc, a_eq) = ruiz_equilibrate(&a_sk, ns, ns, 6);
    let mut b_sc = b_sk.clone();
    for p in 0..ns {
        for j in 0..ns {
            b_sc[p * ns + j] /= dc[p];
        }
    }
    let (mut c_ruiz, _) = ozaki_dgemm_cpu(&a_eq, &b_sc, ns, ns, ns, OzakiScheme::Int8Eth16);
    for i in 0..ns {
        for j in 0..ns {
            c_ruiz[i * ns + j] /= dr[i];
        }
    }
    println!(
        "  Plain INT8-16 (53b)        : rel_frob_err = {:.3e} (degraded by intra-row skew per ETH Sec VIII-E)",
        rel_frobenius_err(&c_plain, &c_sk_ref)
    );
    println!(
        "  Widened SPICE INT8-20 (67b): rel_frob_err = {:.3e} (+14 bits per operand)",
        rel_frobenius_err(&c_wide, &c_sk_ref)
    );
    println!(
        "  Ruiz-Equilibrated INT8-16  : rel_frob_err = {:.3e} (power-of-two D_r A D_c, zero extra GEMMs!)",
        rel_frobenius_err(&c_ruiz, &c_sk_ref)
    );

    Ok(())
}

/// `v(node)` / `i(vsrc)` / `i(lname)` / `i(ename)` labels of the written MNA unknowns, lower-case like ngspice, and
/// their indices in the solution vector. Device-internal nodes (series resistances) are not written.
fn mna_labels(sim: &Simulator) -> (Vec<String>, Vec<usize>) {
    let soa = &sim.topology.soa;
    let mut l: Vec<Option<String>> = vec![None; soa.mna_dim];
    for (i, n) in sim.netlist.node_names.iter().enumerate().skip(1) {
        l[i - 1] = Some(format!("v({})", n.to_ascii_lowercase()));
    }
    let branches = (soa.vsrc_names.iter().zip(&soa.vsrc_branch_idx))
        .chain(soa.ind_names.iter().zip(&soa.ind_branch_idx))
        .chain(soa.ctl_names.iter().zip(&soa.ctl_branch_idx));
    for (name, &br) in branches {
        l[br] = Some(format!("i({})", name.to_ascii_lowercase()));
    }
    let internal = sim.netlist.num_nodes()..soa.num_nodes;
    let mut labels = Vec::with_capacity(l.len());
    let mut cols = Vec::with_capacity(l.len());
    for (i, s) in l.into_iter().enumerate() {
        if internal.contains(&i) {
            continue;
        }
        labels.push(s.unwrap_or_else(|| format!("x({i})")));
        cols.push(i);
    }
    (labels, cols)
}

/// The written columns of solution rows (all of them unless device-internal nodes exist).
fn visible_rows(rows: Vec<Vec<f64>>, cols: &[usize]) -> Vec<Vec<f64>> {
    if rows.first().is_none_or(|r| r.len() == cols.len()) {
        return rows;
    }
    rows.into_iter()
        .map(|r| cols.iter().map(|&c| r[c]).collect())
        .collect()
}

fn raw_vars(labels: &[String]) -> Vec<bench::rawfile::Var> {
    labels
        .iter()
        .map(|n| bench::rawfile::Var {
            name: n.clone(),
            kind: if n.starts_with("i(") {
                "current"
            } else {
                "voltage"
            }
            .to_string(),
        })
        .collect()
}

/// Peak resident set of this process in KiB (`VmHWM` on Linux, `ri_lifetime_max_phys_footprint` on macOS).
#[cfg(target_os = "linux")]
fn peak_rss_kib() -> Option<u64> {
    let s = fs::read_to_string("/proc/self/status").ok()?;
    let line = s.lines().find(|l| l.starts_with("VmHWM:"))?;
    line.split_whitespace().nth(1)?.parse().ok()
}

#[cfg(target_os = "macos")]
fn peak_rss_kib() -> Option<u64> {
    bench::rustsim::read_vm_status(std::process::id()).and_then(|v| v.hwm_kib.or(v.rss_kib))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn peak_rss_kib() -> Option<u64> {
    None
}

#[derive(Default, serde::Serialize)]
struct AnalysisStat {
    analysis: &'static str,
    analysis_us: Option<f64>,
    points: Option<u64>,
}

#[derive(Default, serde::Serialize)]
struct RunStats {
    parse_us: Option<f64>,
    compile_us: Option<f64>,
    solver_kind: Option<String>,
    /// Not separable from `compile_us` with the current `Simulator` facade.
    solver_compile_us: Option<f64>,
    analysis: Option<String>,
    analysis_us: Option<f64>,
    write_us: Option<f64>,
    peak_rss_kib: Option<u64>,
    points: Option<u64>,
    status: Option<String>,
    analyses: Vec<AnalysisStat>,
}

/// Prints every reader diagnostic on stderr (`warning[code]: line N: ...`) and returns the number of warnings.
/// Diagnostics never change the exit code unless `--strict` is given.
fn report_diagnostics(diags: &[Diagnostic]) -> usize {
    let mut warnings = 0;
    for d in diags {
        eprintln!("{}", d.render());
        if d.severity == Severity::Warning {
            warnings += 1;
        }
    }
    if warnings > 0 {
        eprintln!(
            "rustspice: {warnings} reader warning(s): parts of this deck were ignored, approximated or re-interpreted, so the results may differ from SPICE (--strict refuses such decks)"
        );
    }
    warnings
}

/// `rustspice run`: unchanged stdout; optionally a rawfile (written while the analyses run, see [`raw_out`], and
/// only kept when every analysis succeeded) and a stats JSON (also written on failure, with `status = "error: ..."`).
#[allow(clippy::too_many_arguments)]
fn run_deck(
    netlist: &std::path::Path,
    backend: &str,
    osdi: &[PathBuf],
    osdi_time_invariant: bool,
    raw: Option<&std::path::Path>,
    stats_path: Option<&std::path::Path>,
    internal_points: bool,
    strict: bool,
    limits: &ResourceLimits,
) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(r) = raw {
        // never leave a stale or partial rawfile behind a failed run
        let _ = fs::remove_file(r);
    }
    let mut stats = RunStats::default();
    let result = run_deck_inner(
        netlist,
        backend,
        osdi,
        osdi_time_invariant,
        raw,
        &mut stats,
        internal_points,
        strict,
        limits,
    );
    stats.peak_rss_kib = peak_rss_kib();
    stats.status = Some(match &result {
        Ok(()) => "ok".to_string(),
        Err(e) => format!("error: {e}"),
    });
    if let Some(sp) = stats_path {
        if let Ok(text) = serde_json::to_string_pretty(&stats) {
            if let Err(e) = fs::write(sp, text) {
                eprintln!("warning: cannot write stats file {}: {e}", sp.display());
            }
        }
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn run_deck_inner(
    netlist: &std::path::Path,
    backend: &str,
    osdi: &[PathBuf],
    osdi_time_invariant: bool,
    raw: Option<&std::path::Path>,
    stats: &mut RunStats,
    internal_points: bool,
    strict: bool,
    limits: &ResourceLimits,
) -> Result<(), Box<dyn std::error::Error>> {
    let backend_arc = select_backend(backend)?;
    let t0 = Instant::now();
    let mut parsed = rustspice_core::parse_netlist_file_with_osdi(netlist, limits, osdi)?;
    parsed.osdi_time_invariant = osdi_time_invariant;
    stats.parse_us = Some(t0.elapsed().as_secs_f64() * 1e6);
    let n_warnings = report_diagnostics(&parsed.diagnostics);
    for r in &parsed.resistors {
        if rustspice_core::soa::resistance_is_floored(r.resistance) {
            eprintln!(
                "warning: resistor {} has zero resistance; it is stamped as {:e} ohm",
                r.name,
                rustspice_core::soa::ZERO_OHM_SUBSTITUTE
            );
        }
    }
    if strict && n_warnings > 0 {
        return Err(format!(
            "{n_warnings} reader warning(s) treated as errors (--strict): the deck uses constructs RustSpice ignores or approximates"
        )
        .into());
    }
    let t1 = Instant::now();
    let mut sim = Simulator::from_netlist(parsed, backend_arc)?;
    sim.set_limits(*limits);
    sim.transient_solver.options.internal_points = internal_points;
    let compile_us = t1.elapsed().as_secs_f64() * 1e6;
    stats.compile_us = Some(compile_us);
    stats.solver_kind = Some(format!("{:?}", sim.linear_solver.kind));

    println!(
        "=== RustSpice Simulation: {} (Backend: {}, Solver: {:?}, Compile: {:.1} us) ===",
        sim.netlist.title,
        sim.backend.backend_name(),
        sim.linear_solver.kind,
        compile_us
    );

    let (labels, cols) = mna_labels(&sim);
    let mut raw_out = raw.map(raw_out::RawOut::new);
    let title = sim.netlist.title.clone();
    let analyses = sim.netlist.analyses.clone();
    let mut total_us = 0.0;
    let mut total_pts = 0u64;
    let mut kinds: Vec<&'static str> = Vec::new();
    for cmd in analyses {
        match cmd {
            AnalysisCmd::Op => {
                let t_run = Instant::now();
                let res = sim.run_dc_op()?;
                let run_us = t_run.elapsed().as_secs_f64() * 1e6;
                println!(
                    "[DC OP] Converged in {} iterations ({:.1} us, max residual = {:.3e} A)",
                    res.iterations, run_us, res.max_residual
                );
                for node_id in 1..sim.netlist.node_names.len().min(16) {
                    let name = &sim.netlist.node_names[node_id];
                    println!("  V({name}) = {:.9} V", res.solution[node_id - 1]);
                }
                stats.analyses.push(AnalysisStat {
                    analysis: "op",
                    analysis_us: Some(run_us),
                    points: Some(1),
                });
                total_us += run_us;
                total_pts += 1;
                kinds.push("op");
                if let Some(out) = raw_out.as_mut() {
                    out.write_plot(
                        &title,
                        "Operating Point",
                        &raw_vars(&labels),
                        None,
                        &visible_rows(vec![res.solution], &cols),
                    );
                }
            }
            AnalysisCmd::Dc {
                source_name,
                start,
                stop,
                step,
                outer,
            } => {
                let t_run = Instant::now();
                let inner = rustspice_core::DcSweep {
                    name: source_name.clone(),
                    start,
                    stop,
                    step,
                };
                let res = sim.run_dc_analysis(&inner, outer.as_ref())?;
                let run_us = t_run.elapsed().as_secs_f64() * 1e6;
                println!(
                    "[DC Sweep] {} points on `{}` ({} total NR iterations, {:.1} us)",
                    res.sweep_values.len(),
                    source_name,
                    res.total_iterations,
                    run_us
                );
                let n = res.sweep_values.len() as u64;
                stats.analyses.push(AnalysisStat {
                    analysis: "dc",
                    analysis_us: Some(run_us),
                    points: Some(n),
                });
                total_us += run_us;
                total_pts += n;
                kinds.push("dc");
                if let Some(out) = raw_out.as_mut() {
                    // ngspice names the sweep vector after the swept quantity: `v(v-sweep)` / `i(i-sweep)` for a
                    // source, `res-sweep` for a resistor, `temp-sweep` for the temperature
                    let lower = source_name.to_ascii_lowercase();
                    let axis = if lower == "temp" {
                        bench::rawfile::Var {
                            name: "temp-sweep".to_string(),
                            kind: "temp-sweep".to_string(),
                        }
                    } else if lower.starts_with('r') {
                        bench::rawfile::Var {
                            name: "res-sweep".to_string(),
                            kind: "res-sweep".to_string(),
                        }
                    } else if lower.starts_with('i') {
                        bench::rawfile::Var {
                            name: "i(i-sweep)".to_string(),
                            kind: "current".to_string(),
                        }
                    } else {
                        bench::rawfile::Var {
                            name: "v(v-sweep)".to_string(),
                            kind: "voltage".to_string(),
                        }
                    };
                    let mut vars = vec![axis];
                    vars.extend(raw_vars(&labels));
                    out.write_plot(
                        &title,
                        "DC transfer characteristic",
                        &vars,
                        Some(&res.sweep_values),
                        &visible_rows(res.solutions, &cols),
                    );
                }
            }
            AnalysisCmd::Tran {
                tstep,
                tstop,
                tstart,
                tmax,
                uic,
            } => {
                let spec = TranSpec {
                    tstep,
                    tstop,
                    tstart,
                    tmax,
                    uic,
                };
                // the rows go straight into the rawfile (or nowhere): the waveform is never held in memory
                let t_run = Instant::now();
                let (res, write_us) = match raw_out.as_mut() {
                    Some(out) => {
                        let mut vars = vec![bench::rawfile::Var {
                            name: "time".to_string(),
                            kind: "time".to_string(),
                        }];
                        vars.extend(raw_vars(&labels));
                        let w0 = out.write_us();
                        let mut sink = out.tran_sink(&title, &vars, &cols);
                        let res = sim.run_transient_spec_into(&spec, &mut sink)?;
                        sink.finish()?;
                        (res, out.write_us() - w0)
                    }
                    None => (sim.run_transient_spec_into(&spec, &mut DiscardRows)?, 0.0),
                };
                // the encoding and writing of the rows is booked as `write_us`, as when the rawfile was written last
                let run_us = (t_run.elapsed().as_secs_f64() * 1e6 - write_us).max(0.0);
                println!(
                    "[Transient] {} time points up to {:.3e}s ({} steps, {} rejected, {} NR iters, {} LU factorizations, {:.1} us)",
                    res.rows,
                    tstop,
                    res.accepted_steps,
                    res.rejected_steps,
                    res.total_nr_iterations,
                    res.lu_factorizations,
                    run_us
                );
                let n = res.rows as u64;
                stats.analyses.push(AnalysisStat {
                    analysis: "tran",
                    analysis_us: Some(run_us),
                    points: Some(n),
                });
                total_us += run_us;
                total_pts += n;
                kinds.push("tran");
            }
            AnalysisCmd::Ac {
                sweep,
                points,
                fstart,
                fstop,
            } => {
                let t_run = Instant::now();
                let res = sim.run_ac(sweep, points, fstart, fstop)?;
                let run_us = t_run.elapsed().as_secs_f64() * 1e6;
                println!(
                    "[AC Sweep] {} frequency points from {:.3e} Hz to {:.3e} Hz ({:.1} us)",
                    res.frequencies.len(),
                    fstart,
                    fstop,
                    run_us
                );
                let n = res.frequencies.len() as u64;
                stats.analyses.push(AnalysisStat {
                    analysis: "ac",
                    analysis_us: Some(run_us),
                    points: Some(n),
                });
                total_us += run_us;
                total_pts += n;
                kinds.push("ac");
                if let Some(out) = raw_out.as_mut() {
                    let mut vars = vec![bench::rawfile::Var {
                        name: "frequency".to_string(),
                        kind: "frequency".to_string(),
                    }];
                    vars.extend(raw_vars(&labels));
                    let rows: Vec<Vec<(f64, f64)>> = res
                        .solutions
                        .iter()
                        .map(|r| cols.iter().map(|&c| r[c]).collect())
                        .collect();
                    out.write_complex_plot(&title, "AC Analysis", &vars, &res.frequencies, &rows);
                }
            }
            AnalysisCmd::Noise {
                out_pos,
                out_neg,
                input_src,
                sweep,
                points,
                fstart,
                fstop,
            } => {
                let t_run = Instant::now();
                let res =
                    sim.run_noise(out_pos, out_neg, &input_src, sweep, points, fstart, fstop)?;
                let run_us = t_run.elapsed().as_secs_f64() * 1e6;
                println!(
                    "[Noise] {} frequency points ({:.3e}..{:.3e} Hz, onoise_total = {:.4e} V, inoise_total = {:.4e} V, {:.1} us)",
                    res.frequencies.len(),
                    fstart,
                    fstop,
                    res.onoise_total,
                    res.inoise_total,
                    run_us
                );
                let n = res.frequencies.len() as u64;
                stats.analyses.push(AnalysisStat {
                    analysis: "noise",
                    analysis_us: Some(run_us),
                    points: Some(n),
                });
                total_us += run_us;
                total_pts += n;
                kinds.push("noise");
                if let Some(out) = raw_out.as_mut() {
                    let spec_vars = vec![
                        bench::rawfile::Var {
                            name: "frequency".to_string(),
                            kind: "frequency".to_string(),
                        },
                        bench::rawfile::Var {
                            name: "onoise_spectrum".to_string(),
                            kind: "voltage-density".to_string(),
                        },
                        bench::rawfile::Var {
                            name: "inoise_spectrum".to_string(),
                            kind: "voltage-density".to_string(),
                        },
                    ];
                    let spec_rows: Vec<Vec<f64>> = res
                        .onoise_spectrum
                        .iter()
                        .zip(&res.inoise_spectrum)
                        .map(|(&o, &i)| vec![o, i])
                        .collect();
                    out.write_plot(
                        &title,
                        "Noise Spectral Density Curves",
                        &spec_vars,
                        Some(&res.frequencies),
                        &spec_rows,
                    );
                    let tot_vars = vec![
                        bench::rawfile::Var {
                            name: "v(onoise_total)".to_string(),
                            kind: "voltage".to_string(),
                        },
                        bench::rawfile::Var {
                            name: "v(inoise_total)".to_string(),
                            kind: "voltage".to_string(),
                        },
                    ];
                    out.write_plot(
                        &title,
                        "Integrated Noise",
                        &tot_vars,
                        None,
                        &[vec![res.onoise_total, res.inoise_total]],
                    );
                }
            }
        }
    }
    if let Some(from) = sim.linear_solver.demoted_from {
        // The unrolled LU's frozen pivot order became unstable and the pivoting tier took over.
        stats.solver_kind = Some(format!("{:?}>{:?}", from, sim.linear_solver.kind));
        eprintln!(
            "note: {:?} pivot order became numerically unstable; continued with {:?}",
            from, sim.linear_solver.kind
        );
    }
    if !kinds.is_empty() {
        stats.analysis = Some(kinds.join("+"));
        stats.analysis_us = Some(total_us);
        stats.points = Some(total_pts);
    }
    if let (Some(out), Some(raw_path)) = (raw_out, raw) {
        match out.finish() {
            Ok(us) => stats.write_us = Some(us),
            Err(source) => {
                return Err(Box::new(RawWriteError {
                    path: raw_path.to_path_buf(),
                    source,
                }))
            }
        }
    }
    Ok(())
}

/// The `--raw` file could not be written (disk full, read-only or missing directory). Typed so that `main` can exit
/// with [`bench::rustsim::HARNESS_IO_EXIT`] instead of the generic error code of a simulation failure.
#[derive(Debug)]
struct RawWriteError {
    path: PathBuf,
    source: std::io::Error,
}

impl std::fmt::Display for RawWriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "cannot write rawfile {}: {}",
            self.path.display(),
            self.source
        )
    }
}

impl std::error::Error for RawWriteError {}
