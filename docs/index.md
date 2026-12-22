---
title: RustSpice — Pure-Rust Differentiable SPICE, 3-PDK OpenVAF OSDI & Adjoints
description: Clean-room differentiable SPICE circuit simulator (ngspice alternative) with live OpenVAF OSDI PSP103/BSIM4/BSIM3 qualification (<=0.089% err, 1.71x-6.05x faster), KLU-class sparse LU (1.85x-10.52x faster, 69/69 wins), 1/2-tone HB & adjoints, and Apple Metal Ozaki-II FP64.
---

# RustSpice

Clean-room, differentiable SPICE circuit simulation, **3-PDK OpenVAF OSDI foundry transistor qualification**, **large-signal RF Harmonic Balance (`.hb`), shooting `.pss`, load-pull & SOA**, and **single-pass discrete adjoint sensitivity analysis** in Rust — beating `ngspice-47` (SPARSE 1.3 & KLU) across **69 / 69** timed performance cases (**0 losses**, `1.85×–10.52×` e2e, median `2.97×`, under default `--device auto`) and **22 / 22** live 3-PDK foundry OSDI fixtures.

[All RustEDA modules](https://lab-emi.github.io/RustEDA/) · [Benchmarks](https://lab-emi.github.io/RustEDA/benchmarks/) · [Benchmark report](benchmark_report.md) · [3-PDK Foundry OSDI](foundry-qualification.md) · [Ozaki-II GPU study](ozaki_gpu_acceleration.md) · [Development status](development-status.md)

<picture>
  <source media="(prefers-reduced-motion: reduce)" srcset="assets/rustspice-banner.svg">
  <img src="assets/rustspice-banner.gif" alt="RustSpice pipeline: SPICE deck lowered into SoA device kernels and JIT sparse LU solvers to compute transient waveforms and adjoint gradients" width="1200">
</picture>

## Highlights (Apple M6, 12 Cores, Same-Host, 2026-12-22)

| Suite / Benchmark (Apple M6, 12 Cores, Same-Host) | Compute / GPU | RustSpice | Reference (`ngspice-47` SPARSE / KLU) | Delta / Verdict |
| --- | --- | ---: | ---: | --- |
| **3-PDK Foundry OpenVAF OSDI (`PSP103`/`BSIM4`/`BSIM3`)** | **CPU (0% GPU)** | **22 / 22 PASS** (bit-exact) | `ngspice-47` KLU + OSDI | **`≤ 0.089%`** err, **1.71×–6.05× faster** (64b SRAM) |
| **951-case differential accuracy suite (`--teeth`)** | **CPU (0% GPU)** | **874 PASS, 0 FAIL** | Tight `ngspice-47` + `f64` oracles | **0 known gaps, 77 info, 0 blunt (`720/720` sharp)** |
| **Fuzzing & hostile robustness** (`--seed 2`) | **CPU (0% GPU)** | **400 fuzz + 200 mutants** | `ngspice-47` | **400/400 PASS, 200/200 clean (`0` panics)** |
| **71-case performance suite** (Apple M6, 5 reps, `--device auto`) | **CPU (0% GPU)** | **69 / 69 timed faster e2e** | Faster of SPARSE 1.3 / KLU | **1.85×–10.52× e2e (med. 2.97×, `0` losses)**; `O(1)` 2.5 MiB RSS |
| **Large 2D nonlinear arrays (`CircuitKlu`)** (Apple M6, 5 reps) | **CPU (0% GPU)** | **414 ms** (10k MOS) / **469 ms** (13.8k SRAM) | `ngspice-47` KLU (`610 ms` / `1.17 s`) | **1.47×–2.49× faster e2e**, lower peak RSS (`83.4` vs `96.3 MiB`) |
| **6-family `bench-ngspice` (b1–b6)** (Apple M6, 7 reps) | **CPU (0% GPU)** | **1.03×–4.69× e2e** | Faster of SPARSE 1.3 / KLU | **4.69×** vs `.sens` (**49.2×** vs FD loop); **1–8 orders tighter** |
| **Batched DC corners (`bench-batch`)** (Apple M6 Metal DF64) | **Apple M6 Metal GPU** | **1.35M–1.39M diode corners/s** (`96.8 ms` / 131k) | `221 ms` (12T) / `355 ms` (API) | **2.29×–2.33× vs 12T · 3.67×–3.86× vs API**, `0` fallbacks; 100-stage CMOS stays CPU |
| **ETH Ozaki-II Metal GPU FP64 (`bench-ozaki`)** (Apple M6) | **Apple M6 Metal GPU** | **583.7 GFLOP/s** (`235.5 ms`, $n = 4096$) | `381.0 ms` (12T) / `2,151 ms` (1T) | **1.62× vs 12T · 9.13× vs 1T** (`rel_err = 1.51e-15`) |
| **Adjoint gradients** (`∂V/∂θ`, DC / `.sp` / `.hb`) | **CPU (0% GPU)** | **1× `LᵀUᵀ` solve** | Dense `f64` / 50-digit mpmath / FD | **`9.33e-15`** DC (`≤ 7.22e-6` RF/HB FD) |

## Documentation

- [Architecture](architecture.md)
- [3-PDK Foundry OSDI Qualification](foundry-qualification.md)
- [Large-Signal RF (`.hb`, `.pss`, Load-Pull, SOA)](large-signal-rf.md)
- [Benchmark report](benchmark_report.md)
- [GPU batch report](gpu_batch_report.md)
- [ETH Ozaki-II FP64 GPU acceleration](ozaki_gpu_acceleration.md)
- [Development status](development-status.md)

## Known Limits

- **Compact foundry models & analyses**: Live **OpenVAF OSDI v0.3/v0.4** models are qualified across all three open PDKs (`22/22` live fixtures: IHP PSP103, SKY130A BSIM4, GF180MCU D BSIM4/BSIM3 within `≤ 0.089%` of `ngspice-47` at `1.71×–6.05×` speedup, powering `RustSRAM` Liberty characterization). Large-signal RF `.hb` (1/2-tone, `|i+j|` diamond truncation), `.pss`, `.loadpull`/`.sourcepull`, `.step`, and SOA are supported; built-in non-OSDI `LEVEL=8/14/49/54` and `.tf`/`.pz`/`.disto`/`.sens` remain refused loudly.
- **Deep CMOS chain transient scaling**: `b4_cmos_100` runs **1.03×** e2e (`0.78×` like-for-like analysis vs `ngspice-47` SPARSE) due to tighter adaptive LTE accuracy (`5.2×` lower waveform error).
- **GPU execution scope**: Real GPU execution covers Apple Silicon Metal DF64 batched DC Newton solving (`batch_metal.rs`, **1.35M–1.39M diode corners/s**, **2.29×–2.33×** vs 12T CPU; large-workspace 100-stage CMOS batches stay on CPU where CPU is faster), Apple Silicon Metal fused Barrett Ozaki-II FP64 DGEMM/ZGEMM (`metal_gpu.rs`, **583.7 GFLOP/s**, **1.62×** vs 12T CPU for $n \ge 1024$), and NVIDIA `cuda-oxide` FP64 batched DC (`rustspice-backend-cuda-simt::batch`), all governed by unified `--device auto` (default, lazy GPU probing, safe CPU fallback, zero manual overrides); wiring Ozaki-II into 3D Schur-complement / BEM solvers, CUDA-Tile execution, and WebGPU browser dispatch remain future work.
- **Flow scope**: RustSpice powers `RustSRAM` post-layout Liberty characterization, `RustSchem` RFIC PA simulation, `rusteda-ams` co-simulation, and `RustROAD` IR-drop oracle validation (`494` workspace unit/integration tests passing, `0` failed, `17` ignored); full crate audit and historical campaign notes live in [Development status](development-status.md).
