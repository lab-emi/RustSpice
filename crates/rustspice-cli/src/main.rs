// SPDX-License-Identifier: Apache-2.0
//! Command-line interface (`rustspice`) and automated `ngspice` head-to-head verification
//! and performance benchmark runner.

mod bench;
mod measure;
mod raw_out;
mod rf;
mod sweep;

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use clap::{Parser, Subcommand, ValueEnum};
use rusteda_compute::device::{
    select_device, select_device_with_profile, DeviceChoice, HardwareProfile, WorkloadProfile,
    DEVICE_ENV_VAR,
};
use rusteda_compute::GpuRuntime;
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum DeviceArg {
    /// Pure-Rust CPU execution (default across the RustEDA suite).
    Cpu,
    /// Require GPU acceleration (Apple Metal or NVIDIA CUDA).
    Gpu,
    /// Task- and hardware-aware CPU/GPU selection.
    Auto,
    /// Require Apple Silicon Metal GPU execution.
    Metal,
    /// Require NVIDIA CUDA GPU execution.
    Cuda,
}

impl From<DeviceArg> for DeviceChoice {
    fn from(value: DeviceArg) -> Self {
        match value {
            DeviceArg::Cpu => Self::Cpu,
            DeviceArg::Gpu => Self::Gpu,
            DeviceArg::Auto => Self::Auto,
            DeviceArg::Metal => Self::Metal,
            DeviceArg::Cuda => Self::Cuda,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum OutputFormat {
    Text,
    Json,
}

#[derive(Parser, Debug)]
#[command(
    name = "rustspice",
    version,
    about = "Next-Generation Heterogeneous Differentiable SPICE Circuit Simulator",
    after_help = "\
Examples:
  rustspice run circuit.sp
  rustspice run circuit.sp --raw wave.raw --stats stats.json --format json
  rustspice adjoint circuit.sp --target-node out --format json
  rustspice bench-batch --device auto --corners 128,1024,16384
  rustspice bench-ozaki --device gpu --reps 3"
)]
struct Cli {
    /// Compute accelerator (`auto` default, `cpu`, `gpu`, `metal`, `cuda`).
    #[arg(
        long,
        global = true,
        value_enum,
        default_value_t = DeviceArg::Auto,
        env = DEVICE_ENV_VAR
    )]
    device: DeviceArg,
    /// CPU worker threads (`0` = all logical cores).
    #[arg(long, global = true, default_value_t = 0)]
    threads: usize,
    /// Output format (`text` or `json`).
    #[arg(long, global = true, value_enum, default_value_t = OutputFormat::Text)]
    format: OutputFormat,
    /// Suppress non-essential human-readable stdout output.
    #[arg(short = 'q', long, global = true)]
    quiet: bool,
    /// Emit verbose device-selection diagnostics to stderr.
    #[arg(short = 'v', long, global = true)]
    verbose: bool,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Run a SPICE netlist simulation (`.op`, `.dc`, `.ac`, `.noise`, `.tran`)
    Run {
        /// Path to the input SPICE `.sp` / `.cir` netlist file
        netlist: PathBuf,
        /// Explicit execution backend override (`cpu`, `metal`, `cuda-tile`, `cuda-simt`, `wasm`).
        /// When omitted, `--device` governs backend selection.
        #[arg(long)]
        backend: Option<String>,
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
        /// Write `.sp` S-parameter, stability, Noise Figure, and optional EM adjoint JSON output
        #[arg(long)]
        sp_json: Option<PathBuf>,
        #[command(flatten)]
        rf: Box<rf::Options>,
        /// Include complex dS/dY and real metric sensitivities in --sp-json
        #[arg(long)]
        sp_adjoint: bool,
        /// Allow DC-only Touchstone Y blocks in transient analysis (warns).
        #[arg(long)]
        allow_dc_only_snp: bool,
        /// One-based differential port pairs for mixed-mode .sp JSON (e.g. 1:2,3:4).
        #[arg(long,value_delimiter=',',value_parser=parse_diff_pair)]
        diff_pairs: Vec<(usize, usize)>,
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
        /// Pre-load one or more OpenVAF-compiled `.osdi` compact model shared libraries (repeatable)
        #[arg(long = "osdi")]
        osdi: Vec<PathBuf>,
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
    /// Time batched DC operating points on CPU (`run_batch_dc_op`, rayon `cpu_ref`) vs GPU (Apple Metal DF64 / CUDA FP64)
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

fn resolve_run_backend(
    explicit_backend: Option<&str>,
    device: DeviceChoice,
    threads: usize,
    verbose: bool,
) -> Result<(String, String), String> {
    if let Some(b) = explicit_backend {
        return Ok((b.to_owned(), b.to_ascii_lowercase()));
    }
    // Single-circuit SPICE analyses (`.op`/`.dc`/`.ac`/`.noise`/`.tran`) are dominated by
    // sequential sparse LU factorizations; GPU acceleration targets batched multi-corner DC
    // (`bench-batch` / `run_batch_dc_op_with`) and dense Ozaki-II GEMM (`bench-ozaki`).
    let decision = select_device(device, &WorkloadProfile::serial_or_io(threads))
        .map_err(|e| e.to_string())?;
    if verbose {
        eprintln!("[rustspice] {}", decision.summary_line());
    }
    match device {
        DeviceChoice::Cpu | DeviceChoice::Auto => Ok(("cpu".to_owned(), "cpu".to_owned())),
        DeviceChoice::Metal => {
            if verbose {
                eprintln!(
                    "[rustspice] note: single-circuit `run` uses DF64 device-eval emulation (`metal`); GPU compute acceleration targets batched DC (`bench-batch`) and Ozaki-II (`bench-ozaki`)."
                );
            }
            Ok(("metal".to_owned(), "metal".to_owned()))
        }
        DeviceChoice::Gpu => {
            if cfg!(target_os = "macos") {
                Ok(("metal".to_owned(), "metal".to_owned()))
            } else {
                Ok(("cuda-simt".to_owned(), "cuda-simt".to_owned()))
            }
        }
        DeviceChoice::Cuda => Ok(("cuda-simt".to_owned(), "cuda-simt".to_owned())),
    }
}

fn parse_diff_pair(raw: &str) -> Result<(usize, usize), String> {
    let bad = || format!("invalid pair '{raw}', expected positive port indices p:n");
    let (a, b) = raw.split_once(':').ok_or_else(bad)?;
    Ok((a.parse().map_err(|_| bad())?, b.parse().map_err(|_| bad())?))
}

fn main() -> std::process::ExitCode {
    let cli = Cli::parse();
    let format = cli.format;
    match run_cli(cli) {
        Ok(code) => code,
        Err(e) => {
            if matches!(format, OutputFormat::Json) {
                let payload = serde_json::json!({
                    "schema": "rusteda.v1",
                    "tool": "rustspice",
                    "status": "error",
                    "error": e.to_string(),
                });
                eprintln!("{payload}");
            } else {
                eprintln!("Error: {e:?}");
            }
            std::process::ExitCode::from(1)
        }
    }
}

fn run_cli(cli: Cli) -> Result<std::process::ExitCode, Box<dyn std::error::Error>> {
    let device: DeviceChoice = cli.device.into();
    let threads = cli.threads;
    let emit_json = matches!(cli.format, OutputFormat::Json);
    let quiet = cli.quiet;
    let verbose = cli.verbose;

    if threads > 0 {
        let _ = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build_global();
    }

    match cli.command {
        Commands::Run {
            netlist,
            backend,
            osdi,
            osdi_time_invariant,
            raw,
            stats,
            sp_json,
            rf,
            sp_adjoint,
            allow_dc_only_snp,
            diff_pairs,
            internal_points,
            strict,
            max_points,
            max_result_mib,
            max_subckt_depth,
            max_expanded_cards,
            max_expanded_mib,
        } => {
            if osdi_time_invariant && threads == 0 {
                // Participate in the OSDI batches on the simulation thread.
                let _ = rayon::ThreadPoolBuilder::new()
                    .use_current_thread()
                    .build_global();
            }
            let (resolved_backend, device_selected) =
                resolve_run_backend(backend.as_deref(), device, threads, verbose)?;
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
            match run_deck(
                &netlist,
                &resolved_backend,
                device,
                &device_selected,
                &osdi,
                osdi_time_invariant,
                raw.as_deref(),
                stats.as_deref(),
                sp_json.as_deref(),
                &rf,
                sp_adjoint,
                allow_dc_only_snp,
                &diff_pairs,
                internal_points,
                strict,
                emit_json,
                quiet,
                &limits,
            ) {
                Ok(()) => {}
                Err(e) => {
                    if e.downcast_ref::<RawWriteError>().is_some() {
                        eprintln!("Error: {e}");
                        return Ok(std::process::ExitCode::from(
                            bench::rustsim::HARNESS_IO_EXIT as u8,
                        ));
                    }
                    return Err(e);
                }
            }
        }
        Commands::Adjoint {
            netlist,
            target_node,
            osdi,
        } => {
            let limits = ResourceLimits::default();
            let parsed = rustspice_core::parse_netlist_file_with_osdi(&netlist, &limits, &osdi)?;
            let mut sim = Simulator::from_netlist(parsed, select_backend("cpu")?)?;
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
            for osdi_dev in &sim.topology.soa.ext.osdi {
                for p in ["w", "l"] {
                    if osdi_dev.has_real_param(p) {
                        specs.push(ParameterGradSpec::new(osdi_dev.name.clone(), p));
                    }
                }
                if osdi_dev.has_real_param("mult") {
                    specs.push(ParameterGradSpec::new(osdi_dev.name.clone(), "mult"));
                } else if osdi_dev.has_real_param("m") {
                    specs.push(ParameterGradSpec::new(osdi_dev.name.clone(), "m"));
                } else if osdi_dev.has_real_param("area") {
                    specs.push(ParameterGradSpec::new(osdi_dev.name.clone(), "area"));
                }
            }
            for iname in &sim.topology.soa.isrc_names {
                specs.push(ParameterGradSpec::new(iname.clone(), "dc"));
            }
            let t0 = Instant::now();
            let (_op, adj) = sim.run_dc_adjoint(&target_node, &specs)?;
            let adj_us = t0.elapsed().as_secs_f64() * 1e6;
            if emit_json {
                let grads: Vec<serde_json::Value> = specs
                    .iter()
                    .zip(adj.gradients.iter())
                    .map(|(spec, &grad)| {
                        serde_json::json!({
                            "device": spec.device_name,
                            "param": spec.param_name,
                            "gradient": grad,
                        })
                    })
                    .collect();
                let payload = serde_json::json!({
                    "schema": "rusteda.v1",
                    "tool": "rustspice",
                    "command": "adjoint",
                    "netlist": netlist.display().to_string(),
                    "target_node": target_node,
                    "device_requested": device.name(),
                    "device_selected": "cpu",
                    "elapsed_us": adj_us,
                    "gradients": grads,
                });
                println!("{}", serde_json::to_string_pretty(&payload)?);
            } else if !quiet {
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
            std::process::exit(bench::batch_gpu::run(args, device, threads, emit_json));
        }
        Commands::BenchOzaki { reps } => {
            run_bench_ozaki(reps, device, threads, emit_json, verbose)?;
        }
    }
    Ok(std::process::ExitCode::SUCCESS)
}

fn run_bench_ozaki(
    reps: usize,
    device: DeviceChoice,
    threads: usize,
    emit_json: bool,
    verbose: bool,
) -> Result<(), Box<dyn std::error::Error>> {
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

    if !emit_json {
        println!("=== ETH Zurich Ozaki-II (arXiv:2609.37693v1) FP64 Emulation Benchmark ===");
        println!(
            "Protocol: ETH Table II (N(0,1)*2^e, e in [-20, 20)), reps={reps} median, device={}",
            device.name()
        );
        println!();
    }

    let mut json_rows: Vec<serde_json::Value> = Vec::new();
    let mut hw_name = String::from("CPU");

    #[cfg(target_os = "macos")]
    {
        let use_gpu = device != DeviceChoice::Cpu;
        let gpu = if use_gpu {
            match rustspice_backend_metal::metal_gpu::MetalOzakiGpu::new() {
                Ok(g) => Some(g),
                Err(_) if device.allows_cpu_fallback() => None,
                Err(e) => return Err(format!("Metal GPU init failed: {e}").into()),
            }
        } else {
            None
        };
        if let Some(ref g) = gpu {
            hw_name = g.device_name().to_owned();
        }
        let ncpu = if threads > 0 {
            threads
        } else {
            std::thread::available_parallelism()
                .map(|p| p.get())
                .unwrap_or(1)
        };
        if !emit_json {
            println!(
                "Hardware: {hw_name} (Metal UMA zero-copy, fused Barrett reduce + MPS FP16->FP32 + GPU U192->FP64 CRT) vs CPU {ncpu}T faer FP64"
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
        }

        for &n in &[256usize, 512, 1024, 2048, 4096] {
            let a = make_mat(n, n, 0x100 + n as u64, true);
            let b = make_mat(n, n, 0x200 + n as u64, false);
            let flops = 2.0 * (n as f64).powi(3);

            let (c_ref, t_cpu_1t) = faer_dgemm(&a, &b, n, n, n, faer::Parallelism::None);
            let (_, t_cpu_nt) = faer_dgemm(&a, &b, n, n, n, faer::Parallelism::Rayon(0));
            let cpu_1t_gflops = flops / (t_cpu_1t * 1e-3) / 1e9;
            let cpu_nt_gflops = flops / (t_cpu_nt * 1e-3) / 1e9;

            let mut hw = HardwareProfile::detect().clone();
            if let Some(ref mut g) = hw.gpu {
                if g.runtime == GpuRuntime::Metal && g.unified_memory {
                    // Calibrated against fused-Barrett Metal Ozaki-II + faer 12T FP64 on Apple Silicon.
                    hw.cpu_1t_fp64_gflops = 40.0;
                    g.ozaki_fp64_gflops = g.ozaki_fp64_gflops.max(670.0);
                    g.cold_init_ms = 0.2;
                }
            }
            let mut wl = WorkloadProfile::spice_dense_gemm(n, n, n, ncpu, gpu.is_some());
            if gpu.is_some() {
                wl.gpu_warm = true;
            }
            let auto_dec = select_device_with_profile(DeviceChoice::Auto, &wl, &hw);
            if verbose {
                if let Ok(ref d) = auto_dec {
                    eprintln!("[rustspice] n={n}: {}", d.summary_line());
                }
            }
            let auto_sel = auto_dec
                .as_ref()
                .map_or("cpu", |d| d.selected.name())
                .to_owned();

            let scheme = OzakiScheme::best_for_metal_k(n);
            let label = match scheme {
                OzakiScheme::MetalFp16Slab16 => "M16-16",
                OzakiScheme::MetalFp16ZeroSlab17 => "M16-17",
                OzakiScheme::MetalFp16ZeroSlab19 => "M16-19",
                _ => "other",
            };
            if let Some(ref g) = gpu {
                let (c_gpu, t_gpu) = g
                    .dgemm_f64_steady(&a, &b, n, n, n, scheme, reps)
                    .map_err(|e| format!("Metal Ozaki failed at n={n}: {e}"))?;
                let err = rel_frobenius_err(&c_gpu, &c_ref);
                let gpu_gflops = flops / (t_gpu.total_ms * 1e-3) / 1e9;
                if emit_json {
                    json_rows.push(serde_json::json!({
                        "n": n,
                        "scheme": label,
                        "cpu_1t_ms": t_cpu_1t,
                        "cpu_nt_ms": t_cpu_nt,
                        "gpu_total_ms": t_gpu.total_ms,
                        "scale_ms": t_gpu.scale_reduce_ms,
                        "gpu_mm_ms": t_gpu.gemm_ms,
                        "gpu_crt_ms": t_gpu.crt_reconstruct_ms,
                        "cpu_1t_gflops": cpu_1t_gflops,
                        "cpu_nt_gflops": cpu_nt_gflops,
                        "gpu_gflops": gpu_gflops,
                        "speedup_vs_1t": t_cpu_1t / t_gpu.total_ms,
                        "speedup_vs_nt": t_cpu_nt / t_gpu.total_ms,
                        "rel_frob_err": err,
                        "auto_selected_device": auto_sel,
                    }));
                } else {
                    println!(
                        "{:<6} {:<8} {:>7.2}ms {:>7.2}ms {:>7.2}ms {:>7.2}ms {:>7.2}ms {:>7.2}ms {:>9.1} {:>10.2e}  (1T={:.1}, NT={:.1}, vs1T={:.2}x, vsNT={:.2}x, auto={})",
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
                        auto_sel,
                    );
                }
            } else if emit_json {
                json_rows.push(serde_json::json!({
                    "n": n,
                    "scheme": label,
                    "cpu_1t_ms": t_cpu_1t,
                    "cpu_nt_ms": t_cpu_nt,
                    "cpu_1t_gflops": cpu_1t_gflops,
                    "cpu_nt_gflops": cpu_nt_gflops,
                    "auto_selected_device": auto_sel,
                }));
            } else {
                println!(
                    "{:<6} {:<8} {:>7.2}ms {:>7.2}ms {:>9} {:>9} {:>9} {:>9} {:>9} {:>10}  (1T={:.1}, NT={:.1}, auto={})",
                    n, label, t_cpu_1t, t_cpu_nt, "cpu-only", "-", "-", "-", "-", "-", cpu_1t_gflops, cpu_nt_gflops, auto_sel
                );
            }
        }

        // Complex 3M ZGEMM test at n = 1024 (e.g. batched multi-port .ac Schur panel)
        if let Some(ref g) = gpu {
            if !emit_json {
                println!();
            }
            let nc = 1024usize;
            let ar = make_mat(nc, nc, 11, true);
            let ai = make_mat(nc, nc, 12, true);
            let br = make_mat(nc, nc, 13, false);
            let bi = make_mat(nc, nc, 14, false);
            let (zr, zi, tz) =
                ozaki_zgemm_3m_with(&ar, &ai, &br, &bi, nc, nc, nc, |x, y, m, n, k| {
                    g.dgemm_f64_steady(x, y, m, n, k, OzakiScheme::MetalFp16Slab16, 3)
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
            if !emit_json {
                println!(
                    "Complex 3M ZGEMM (n={nc}, 3x16=48 Metal GEMMs vs 4x native): GPU {:.2} ms ({:.1} eff FP64 GFLOP/s), CPU-NT ~{:.2} ms | err_re={:.2e}, err_im={:.2e}",
                    tz.total_ms,
                    zflops / (tz.total_ms * 1e-3) / 1e9,
                    4.0 * t_r1,
                    err_re,
                    err_im
                );
            }
        }
    }

    if emit_json {
        let payload = serde_json::json!({
            "schema": "rusteda.v1",
            "tool": "rustspice",
            "command": "bench-ozaki",
            "device_requested": device.name(),
            "hardware": hw_name,
            "reps": reps,
            "dgemm": json_rows,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(());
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
    #[serde(skip_serializing_if = "Vec::is_empty")]
    diagnostics: Vec<Diagnostic>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    soa_violations: Vec<rustspice_core::watchdog::Violation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_dt_k: Option<f64>,
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    measurements: std::collections::BTreeMap<String, f64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    fourier: Vec<serde_json::Value>,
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
    device_requested: DeviceChoice,
    device_selected: &str,
    osdi: &[PathBuf],
    osdi_time_invariant: bool,
    raw: Option<&std::path::Path>,
    stats_path: Option<&std::path::Path>,
    sp_json: Option<&std::path::Path>,
    rf: &rf::Options,
    sp_adjoint: bool,
    allow_dc_only_snp: bool,
    diff_pairs: &[(usize, usize)],
    internal_points: bool,
    strict: bool,
    emit_json: bool,
    quiet: bool,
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
        sp_json,
        rf,
        sp_adjoint,
        allow_dc_only_snp,
        diff_pairs,
        &mut stats,
        internal_points,
        strict,
        emit_json || quiet,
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
    if result.is_ok() && emit_json {
        let payload = serde_json::json!({
            "schema": "rusteda.v1",
            "tool": "rustspice",
            "command": "run",
            "netlist": netlist.display().to_string(),
            "device_requested": device_requested.name(),
            "device_selected": device_selected,
            "backend": backend,
            "stats": stats,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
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
    sp_json: Option<&std::path::Path>,
    rf: &rf::Options,
    sp_adjoint: bool,
    allow_dc_only_snp: bool,
    diff_pairs: &[(usize, usize)],
    stats: &mut RunStats,
    internal_points: bool,
    strict: bool,
    suppress_stdout: bool,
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
    sim.transient_solver.options.allow_dc_only_snp = allow_dc_only_snp;
    sim.transient_solver.options.internal_points = internal_points;
    let compile_us = t1.elapsed().as_secs_f64() * 1e6;
    stats.compile_us = Some(compile_us);
    stats.solver_kind = Some(format!("{:?}", sim.linear_solver.kind));

    if !suppress_stdout {
        println!(
            "=== RustSpice Simulation: {} (Backend: {}, Solver: {:?}, Compile: {:.1} us) ===",
            sim.netlist.title,
            sim.backend.backend_name(),
            sim.linear_solver.kind,
            compile_us
        );
    }

    let (labels, cols) = mna_labels(&sim);
    let mut raw_out = raw.map(raw_out::RawOut::new);
    let title = sim.netlist.title.clone();
    let rules = rf.rules()?;
    let sweeping = sim.netlist.rf.pull.is_some() || !sim.netlist.rf.steps.is_empty();
    if rf.sweep_json.is_some() && !sweeping {
        return Err("--sweep-json requires .step, .loadpull or .sourcepull".into());
    }
    let analyses = if sweeping {
        Vec::new()
    } else {
        sim.netlist.analyses.clone()
    };
    let mut total_us = 0.0;
    let mut total_pts = 0u64;
    let mut kinds: Vec<&'static str> = Vec::new();
    if sweeping {
        let start = Instant::now();
        total_pts = sweep::Sweep {
            path: netlist,
            osdi,
            limits,
            options: rf,
            soa: rules.as_ref(),
            strict,
        }
        .run(&sim, stats, suppress_stdout)?;
        total_us = start.elapsed().as_secs_f64() * 1e6;
        kinds.push("sweep");
        stats.analyses.push(AnalysisStat {
            analysis: "sweep",
            analysis_us: Some(total_us),
            points: Some(total_pts),
        });
    }
    for cmd in analyses {
        match cmd {
            AnalysisCmd::Op => {
                let t_run = Instant::now();
                let res = sim.run_dc_op()?;
                if let Some(limits) = rules.as_ref() {
                    rf::inspect(
                        &sim,
                        limits,
                        stats,
                        std::slice::from_ref(&res.solution),
                        &[0.],
                    )?;
                }
                let run_us = t_run.elapsed().as_secs_f64() * 1e6;
                if !suppress_stdout {
                    println!(
                        "[DC OP] Converged in {} iterations ({:.1} us, max residual = {:.3e} A)",
                        res.iterations, run_us, res.max_residual
                    );
                    for node_id in 1..sim.netlist.node_names.len().min(16) {
                        let name = &sim.netlist.node_names[node_id];
                        println!("  V({name}) = {:.9} V", res.solution[node_id - 1]);
                    }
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
                measure::real(
                    &sim,
                    stats,
                    suppress_stdout,
                    "dc",
                    &res.sweep_values,
                    &res.solutions,
                )?;
                let run_us = t_run.elapsed().as_secs_f64() * 1e6;
                if !suppress_stdout {
                    println!(
                        "[DC Sweep] {} points on `{}` ({} total NR iterations, {:.1} us)",
                        res.sweep_values.len(),
                        source_name,
                        res.total_iterations,
                        run_us
                    );
                }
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
                let (res, write_us) = if rules.is_some()
                    || !sim.netlist.rf.four.is_empty()
                    || !sim.netlist.rf.meas.is_empty()
                {
                    let recorded = sim.run_transient_spec(&spec)?;
                    measure::real(
                        &sim,
                        stats,
                        suppress_stdout,
                        "tran",
                        &recorded.time_points,
                        &recorded.waveforms,
                    )?;
                    if let Some(limits) = rules.as_ref() {
                        rf::inspect(
                            &sim,
                            limits,
                            stats,
                            &recorded.waveforms,
                            &recorded.time_points,
                        )?;
                    }
                    let mut write_us = 0.;
                    if let Some(out) = raw_out.as_mut() {
                        let w0 = out.write_us();
                        rf::waveform(&sim, out, &recorded.time_points, &recorded.waveforms);
                        write_us = out.write_us() - w0;
                    }
                    (
                        rustspice_solver::TranStats {
                            rows: recorded.time_points.len(),
                            total_nr_iterations: recorded.total_nr_iterations,
                            lu_factorizations: recorded.lu_factorizations,
                            accepted_steps: recorded.accepted_steps,
                            rejected_steps: recorded.rejected_steps,
                        },
                        write_us,
                    )
                } else {
                    match raw_out.as_mut() {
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
                    }
                };
                stats
                    .diagnostics
                    .extend_from_slice(&sim.transient_solver.diagnostics);
                // the encoding and writing of the rows is booked as `write_us`, as when the rawfile was written last
                let run_us = (t_run.elapsed().as_secs_f64() * 1e6 - write_us).max(0.0);
                if !suppress_stdout {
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
                }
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
                measure::ac(&sim, stats, suppress_stdout, &res)?;
                let run_us = t_run.elapsed().as_secs_f64() * 1e6;
                if !suppress_stdout {
                    println!(
                        "[AC Sweep] {} frequency points from {:.3e} Hz to {:.3e} Hz ({:.1} us)",
                        res.frequencies.len(),
                        fstart,
                        fstop,
                        run_us
                    );
                }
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
                if !suppress_stdout {
                    println!(
                        "[Noise] {} frequency points ({:.3e}..{:.3e} Hz, onoise_total = {:.4e} V, inoise_total = {:.4e} V, {:.1} us)",
                        res.frequencies.len(),
                        fstart,
                        fstop,
                        res.onoise_total,
                        res.inoise_total,
                        run_us
                    );
                }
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
            AnalysisCmd::Sp {
                sweep,
                points,
                fstart,
                fstop,
                donoise,
            } => {
                let t_run = Instant::now();
                let mut res = if sp_adjoint {
                    sim.run_sp_adjoint(sweep, points, fstart, fstop, donoise, &rf.adjoint_params)?
                } else {
                    sim.run_sp(sweep, points, fstart, fstop, donoise, false)?
                };
                res.set_diff_pairs(diff_pairs)?;
                measure::sp(&sim, stats, suppress_stdout, &res)?;
                let run_us = t_run.elapsed().as_secs_f64() * 1e6;
                if !suppress_stdout {
                    let nf_str = if let (Some(&nf0), Some(&nfm0)) =
                        (res.nf_db.first(), res.nf_min_db.first())
                    {
                        format!(", NF[0]={nf0:.2} dB (NFmin={nfm0:.2} dB)")
                    } else {
                        String::new()
                    };
                    println!(
                        "[SP] {}-port, {} frequency points ({:.3e}..{:.3e} Hz{nf_str}, {:.1} us)",
                        res.num_ports,
                        res.frequencies.len(),
                        fstart,
                        fstop,
                        run_us
                    );
                }
                if let Some(sp_path) = sp_json {
                    fs::write(sp_path, serde_json::to_string_pretty(&res)?)?;
                }
                let n = res.frequencies.len() as u64;
                stats.analyses.push(AnalysisStat {
                    analysis: "sp",
                    analysis_us: Some(run_us),
                    points: Some(n),
                });
                total_us += run_us;
                total_pts += n;
                kinds.push("sp");
            }
        }
    }
    let need_hb_adjoint = rf.hb_adjoint
        || rf.hb_adjoint_json.is_some()
        || !rf.hb_adjoint_metrics.is_empty()
        || !rf.hb_adjoint_peak.is_empty();
    for kind in ["hb", "pss"] {
        let start = Instant::now();
        if sweeping
            && !need_hb_adjoint
            && raw_out.is_none()
            && rf.hb_json.is_none()
            && rf.pss_json.is_none()
        {
            break;
        }
        let (mut data, path) = if kind == "hb" {
            let Some(spec) = sim.netlist.rf.hb.clone() else {
                if rf.hb_json.is_some() || need_hb_adjoint {
                    return Err("--hb-json requires .hb".into());
                }
                continue;
            };
            (
                if need_hb_adjoint {
                    let opts = rustspice_solver::hb::adjoint::AdjointOptions {
                        params: rf.adjoint_params.clone(),
                        metrics: rf.hb_adjoint_metrics.clone(),
                        peaks: rf.hb_adjoint_peak.clone(),
                        timing: rf.adjoint_timing,
                    };
                    let mut data = sim.run_hb_adjoint(&spec, None, rf.hb_gmres_threshold, &opts)?;
                    rf::write(rf.hb_adjoint_json.as_ref(), &data.adjoint)?;
                    if !rf.hb_adjoint && rf.hb_adjoint_json.is_some() {
                        data.adjoint = None;
                    }
                    data
                } else {
                    sim.run_hb(&spec, None, rf.hb_gmres_threshold)?
                },
                rf.hb_json.as_ref(),
            )
        } else {
            let Some(spec) = sim.netlist.rf.pss.clone() else {
                if rf.pss_json.is_some() {
                    return Err("--pss-json requires .pss".into());
                }
                continue;
            };
            (sim.run_pss(&spec)?, rf.pss_json.as_ref())
        };
        let us = start.elapsed().as_secs_f64() * 1e6;
        let points = data.harmonics.len() as u64;
        total_pts += points;
        total_us += us;
        kinds.push(kind);
        stats.analyses.push(AnalysisStat {
            analysis: kind,
            analysis_us: Some(us),
            points: Some(points),
        });
        rf::check_spectrum(&sim, &mut data, rules.as_ref(), stats)?;
        measure::spectrum(&sim, stats, suppress_stdout, kind, &data)?;
        rf::write(path, &data)?;
        rf::report(&data, suppress_stdout)?;
        if data.tones_hz.len() == 1 {
            if let Some(out) = raw_out.as_mut() {
                rf::waveform(&sim, out, &data.times, &data.samples);
            }
        }
    }
    for v in stats.soa_violations.iter().take(32) {
        eprintln!(
            "SOA {} {} {} {:.6} {} exceeds {}",
            v.severity, v.device, v.rule, v.measured, v.unit, v.limit
        );
    }
    if stats.soa_violations.len() > 32 {
        eprintln!(
            "SOA: {} additional violations in stats",
            stats.soa_violations.len() - 32
        );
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
    if rf.strict_soa && stats.soa_violations.iter().any(|v| v.severity == "error") {
        return Err("error-level SOA violation (--strict-soa)".into());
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
