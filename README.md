<!-- SPDX-License-Identifier: Apache-2.0 -->
<p align="center">
  <img src="docs/assets/rustspice-wordmark.svg" alt="RustSpice — Differentiable SPICE & adjoints" width="360">
</p>

<p align="center">
  <strong>Clean-room, differentiable pure-Rust SPICE circuit simulator with live 3-PDK OpenVAF OSDI compact models, KLU-class sparse LU, discrete adjoints &amp; Apple Metal FP64 (ngspice alternative).</strong><br>
  1.47×–11.5× faster than ngspice-47 (69/69 perf cases, 0 losses) · 22/22 live 3-PDK foundry OSDI fixtures (≤ 0.089% err, 1.71×–6.05× faster) · 874/874 PASS<br><br>
  <a href="https://lab-emi.github.io/RustEDA/modules/rustspice/">Documentation</a> ·
  <a href="https://github.com/lab-emi/RustEDA">RustEDA Suite</a> ·
  <a href="docs/benchmark_report.md">Benchmarks vs ngspice-47</a> ·
  <a href="docs/large-signal-rf.md">Harmonic balance, shooting and load pull</a> ·
  <a href="docs/foundry-qualification.md">3-PDK Foundry OSDI</a> ·
  <a href="docs/ozaki_gpu_acceleration.md">Ozaki-II Metal GPU</a> ·
  <a href="LICENSE">Apache-2.0</a>
</p>

<picture>
  <source media="(prefers-reduced-motion: reduce)" srcset="docs/assets/rustspice-banner.svg">
  <img src="docs/assets/rustspice-banner.gif" alt="RustSpice pipeline: SPICE deck lowered into SoA device kernels and JIT sparse LU solvers to compute transient waveforms and adjoint gradients" width="1200">
</picture>

## Why RustSpice

RustSpice compiles SPICE netlists (`.op`, `.dc`, `.tran`, `.ac`, `.noise`) into contiguous **Structure-of-Arrays (SoA)** device kernels and **topology-specialized sparse LU solvers** (`Cranelift` JIT + KLU-class `CircuitSparseLu` + `FaerSupernodal`), running **1.47×–11.5× faster end-to-end than ngspice-47 (SPARSE 1.3 & KLU)** across **all 69 / 69 timed performance cases** — including 10k-MOSFET inverter arrays, 13.8k-MOSFET 6T SRAM transients, 3D resistor meshes, and 100k-device SoA arrays — while passing **874 / 874** judgeable cases in the 951-case differential accuracy corpus (**0 known gaps, 0 failures**), loading live **OpenVAF OSDI v0.3/v0.4** Verilog-A compact models, and computing exact **1× `LᵀUᵀ` discrete adjoint gradients** (`∂V/∂θ`).

| Benchmark & Verification Suite (Apple M6, 12 Cores, Same-Host) | Compute / GPU | RustSpice | Reference (`ngspice-47` SPARSE / KLU) | Delta / Verdict |
| --- | --- | ---: | ---: | --- |
| **3-PDK Foundry OpenVAF OSDI (Phase 9A)** | **CPU (0% GPU)** | **22 / 22 PASS** (bit-exact) | `ngspice-47` KLU + OSDI | **`≤ 0.089%`** err (PSP103/BSIM4/BSIM3), **1.71×–6.05× faster** (64b SRAM) |
| **951-case differential suite (`--teeth`)** | **CPU (0% GPU)** | **874 PASS, 0 FAIL** | Tight `ngspice-47` + `f64` oracles | **0 known gaps, 77 info, 0 blunt (`720/720` sharp)** |
| **Fuzzing & hostile robustness** (`--seed 2`) | **CPU (0% GPU)** | **400 fuzz + 200 mutants** | `ngspice-47` | **400/400 PASS, 200/200 clean (`0` panics)** |
| **71-case performance suite** (Apple M6, 5 reps) | **CPU (0% GPU)** | **69 / 69 timed faster e2e** | Faster of SPARSE 1.3 / KLU | **1.91×–11.5× e2e (`0` losses)**; `O(1)` 2.3 MiB streaming RSS |
| **Large 2D nonlinear arrays** (`CircuitKlu`, 5 reps) | **CPU (0% GPU)** | **414 ms** (10k MOS) / **469 ms** (13.8k SRAM) | `ngspice-47` KLU (`610 ms` / `1.17 s`) | **1.47×–2.49× faster e2e**, lower RSS (`83.4` vs `96.3 MiB`) |
| **6-family `bench-ngspice` (b1–b6)** (Apple M6, 7 reps) | **CPU (0% GPU)** | **1.03×–4.69× e2e** | Faster of SPARSE 1.3 / KLU | **4.69×** vs `.sens` (**49.2×** vs FD loop); **1–8 orders tighter** |
| **Batched DC corners (`bench-batch`)** (Apple M6 Metal DF64) | **Apple M6 Metal GPU** | **1.56M diode corners/s** (`84.1 ms` / 131k) | `222 ms` (12T `cpu_ref`) / `420 ms` (API) | **2.64× vs 12T · 4.99× vs API**, `0` fallbacks (`8.9e-15–1.2e-12`) |
| **ETH Ozaki-II Metal GPU FP64 (`bench-ozaki`)** (Apple M6) | **Apple M6 Metal GPU** | **672.0 GFLOP/s** (`204.5 ms`, $n = 4096$) | `370.0 ms` (12T) / `2,183 ms` (1T) `faer` | **1.81× vs 12T · 10.67× vs 1T** (`1.51e-15` rel. err) on zero-FP64 GPU |

## Core Capabilities

- **Full SPICE frontend, built-in compact devices & live OpenVAF OSDI**: Parses `.op`/`.dc`/`.tran`/`.ac`/`.noise` with `.if`/`.elseif`/`.else`/`.endif`, `.param`/`.func`, `.include`/`.lib`, `.subckt PARAMS`, `.temp`/`tc1`/`tc2`, `.ic`/`uic`, `.nodeset`, `.osdi`/`.control pre_osdi`, waveforms/breakpoints, and `ResourceLimits`. Evaluates `R`/`C`/`L`/`K`, `V`/`I`/`E`/`F`/`G`/`H` (`POLY(1)`), behavioral `B` (forward-mode AD), switches `S`/`W`, lossless/lossy transmission lines `T`/`O`, extended diodes, BJT Gummel-Poon (`Q`), JFET (`J`), Statz MESFET (`Z`), MOSFET `LEVEL=1, 2, 3, 4 (BSIM1), 6 (Sakurai-Newton)`, plus dynamic **OpenVAF OSDI v0.3/v0.4** Verilog-A `.osdi` compact models (`--osdi`, verified to `3.25e-19 A` vs `ngspice-47`).
- **Four-tier adaptive sparse LU + SoA SIMD**: 64-byte aligned `DeviceSoaBuffer`, conflict-free `CscGatherTable`, `CraneliftTopologyJit` (`x86_64`/`AArch64`), clean-room KLU-class **`CircuitSparseLu`** (Kuhn/MC21 transversal + Tarjan BTF + per-block AMD + Gilbert-Peierls LU + zero-allocation `refactor_block`), `FaerSupernodal` for dense-front 3D grids, adaptive LTE `.tran` (`BE -> BE -> BDF-2 -> Trapezoidal`), complex `.ac` & adjoint `.noise` ($Y(j\omega)^T \lambda = e_{\text{out}}$), and `O(1)` streaming rawfiles.
- **Single-pass discrete adjoint sensitivities**: Computes exact DC parameter gradients `∂V/∂θ` (`9.33e-15` scale-normalized vs dense `f64` oracle; `1.2e-10`–`4.3e-10` vs 50-digit mpmath) via one `LᵀUᵀ` back-solve, with optional `PyO3` / `DLPack` adapter crate (`rustspice-py`) kept outside core Rust crates.
- **Persistent Mixed-Signal `TransientSession` & Double-Buffered OSDI Rollback (`rusteda-ams`)**: Exposes an in-process step-wise `TransientSession` with tentative-step rollback (double-buffered OpenVAF OSDI instance state verified to `≤ 1e-12 V` on IHP `psp103` / `psp103_nqs`) and dynamic bridge-conductance LU invalidation, powering `rusteda-ams` lock-step mixed-signal co-simulation at **`2.86%` idle overhead** (`4 fs` crossing accuracy) across all 3 open PDKs.
- **Hardware GPU acceleration & unified `--device auto`**: Exposes global `--device <auto|cpu|gpu|metal|cuda>` (default `auto`, honoring `$RUSTEDA_DEVICE`, with guaranteed CPU fallback when neither Metal nor CUDA is available), `--threads 0`, and `--format <text|json>`. Ships three GPU paths: (1) **Apple Silicon Metal DF64 Batched DC Newton solver** (`batch_metal.rs`, `fastMathEnabled=NO` + exact `ldexp` power-of-two dynamic scaling, hitting **1.56M corners/s** / **2.64×** vs 12T CPU / **4.99×** vs CPU API with `0` fallbacks), (2) **Apple Silicon Metal ETH Ozaki-II** FP64 DGEMM/ZGEMM (`metal_gpu.rs`, fused multi-modulus Barrett reduction + 4-plane aligned `MPSMatrix` + GPU `U192→FP64` CRT, hitting **672.0 GFLOP/s** / **1.81×** vs 12T CPU at `1.51e-15` rel. err), and (3) NVIDIA `cuda-oxide` FP64 batched DC (`rustspice-backend-cuda-simt::batch`).

## Quick Start

```sh
# Build the CLI (or via superproject: ./dev build RustSpice --release)
cargo build --release -p rustspice-cli

# Run a 5-stage CMOS inverter chain transient simulation (--device auto default; load .osdi via --osdi)
target/release/rustspice run examples/cmos_ring_oscillator.sp --format json

# Compute discrete adjoint sensitivities
target/release/rustspice adjoint examples/cmos_ring_oscillator.sp --target-node out --format json

# Verify accuracy & benchmark against ngspice-47, Metal DF64 batched DC & Metal Ozaki-II FP64
target/release/rustspice bench-suite --no-timing --no-fuzz --scale small --teeth
target/release/rustspice bench-ngspice --reps 7 --output .work/benchmark-report.md
target/release/rustspice bench-batch --device auto --corners 128,1024,16384
target/release/rustspice bench-ozaki --device auto --reps 5
```

See [Architecture](docs/architecture.md), [Benchmark Report](docs/benchmark_report.md), [GPU Batch Report](docs/gpu_batch_report.md), [Ozaki-II Metal GPU Study](docs/ozaki_gpu_acceleration.md), and [Development Status](docs/development-status.md).

## RF ports and transient models

Use `P1 in 0 portnum=1 z0=20+15j` or a voltage source with `portnum` to define an RF port. A reference can be real, `R±jX`, `R±Xj` or `(R,X)`, with a finite positive real part. The `.sp` solver uses Kurokawa power waves and the same transmission-line ABCD equations as `.ac`. The JSON `z0_ohm` array contains real parts. `z0_imag_ohm` appears when any port has a reactive reference.

```sh
rustspice run transformer.sp --sp-json waves.json --diff-pairs 1:2,3:4
```

Pair numbers are one-based positions in the port-number-sorted matrix. Each pair lists the positive terminal first. The terminals must have equal references and each terminal can belong to at most one pair. The optional `mixed_mode` block gives `sdd`, `scc`, `sdc` and `scd` for the normalized difference and sum waves. The first letter after `s` denotes output mode. Each frequency holds a row-major matrix in the requested pair order.

A `Y` Touchstone element works in `.op`, `.dc`, `.ac`, `.noise`, `.sp` and `.hb`. For `.tran`, first generate a passive model with `rustems fit balun.s4p --out-spice balun.sp`. Include that file and instantiate its subcircuit with the port nodes followed by the reference node. The explicit `--allow-dc-only-snp` approximation discards frequency dependence and issues a warning on stderr and in `--stats`.

A positive `m=` on an `X` card represents parallel subcircuits. An explicitly declared subcircuit parameter named `m` retains its existing meaning. Integer arrays through 64 cells have separate internal nodes and thermal states. Larger arrays and fractional multiplicities use a representative cell with scaled terminal currents and independent noise power. Passive `r=`, `c=` and `l=` expressions use the local `.param` or `.params` scope.

## Scope & Current Limits

- **Compact foundry models**: Live **OpenVAF OSDI v0.3/v0.4** Verilog-A models are now qualified across all three open PDKs (**22/22** fixtures covering IHP SG13G2 **PSP103** `≤ 0.043%`, SKY130A **BSIM4** `≤ 0.089%`, and GF180MCU D **BSIM4/BSIM3** `≤ 0.023%` at `1.71×–6.05×` speedup vs `ngspice-47`, powering `RustSRAM` 3-corner Liberty characterization; see [Foundry Qualification](docs/foundry-qualification.md)). Built-in non-OSDI `LEVEL=8/14/49/54` remain refused loudly unless provided as `.osdi` libraries.
- **Analyses**: `.op`, `.dc`, `.tran`, `.ac`, `.noise`, `.sp`, [`.hb`, `.pss`, RF parameter sweeps and pull grids](docs/large-signal-rf.md), and DC discrete adjoints are supported. `.tf`, `.pz`, `.disto` and `.sens` remain unsupported.
- **Remaining performance trade-offs**: `b4_cmos_100` runs **1.03×** e2e (`0.78×` like-for-like analysis vs `ngspice-47` SPARSE) because tighter LTE tolerances take more internal steps (`5.2×` lower waveform error).
- **GPU maturity**: Real GPU kernels run in `rustspice-backend-metal` (Apple Silicon Metal DF64 batched DC Newton solver & fused Barrett Ozaki-II FP64 DGEMM/ZGEMM) and `rustspice-backend-cuda-simt::batch` (NVIDIA CUDA FP64 batched DC), with `--device auto` selecting CPU vs GPU by matrix/batch size and per-thread workspace cache fit and falling back safely to CPU whenever no GPU is available; wiring Ozaki-II into 3D Schur-complement / BEM solvers, CUDA-Tile execution, and WebGPU browser dispatch remain future work.
- **Core independence**: `rustspice-core` and `rustspice-solver` never depend on Python or PyTorch (`rustspice-py` is a separate optional adapter crate).

## License

Apache-2.0 — see [LICENSE](LICENSE).
