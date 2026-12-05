# RustSpice

Clean-room, differentiable SPICE circuit simulation and discrete adjoint sensitivity analysis in Rust.

[All RustEDA modules](https://lab-emi.github.io/RustEDA/) · [Benchmarks](https://lab-emi.github.io/RustEDA/benchmarks/) · [Benchmark report](benchmark_report.md) · [Ozaki-II GPU study](ozaki_gpu_acceleration.md) · [Development status](development-status.md)

<picture>
  <source media="(prefers-reduced-motion: reduce)" srcset="assets/rustspice-banner.svg">
  <img src="assets/rustspice-banner.gif" alt="RustSpice pipeline: SPICE deck lowered into SoA device kernels and JIT sparse LU solvers to compute transient waveforms and adjoint gradients" width="1200">
</picture>

## Highlights

| Suite / Benchmark (2026-12-05 unless noted) | RustSpice | Reference (`ngspice-47` SPARSE / KLU) | Delta / Verdict |
| --- | ---: | ---: | --- |
| **951-case differential accuracy suite (`--teeth`)** | **874 PASS, 0 FAIL** | Tight `ngspice-47` + `f64` oracles | **0 known gaps, 77 info, 0 blunt (`720/720` sharp)** |
| **Fuzzing & hostile robustness** (`--seed 2`) | **400 fuzz + 200 mutants** | `ngspice-47` | **400/400 PASS, 200/200 clean (`0` panics)** |
| **71-case performance suite** (Apple M6, 5 reps) | **69 / 69 timed faster e2e** | Faster of SPARSE 1.3 / KLU | **1.91×–11.5× e2e (`0` losses)**; `O(1)` 2.3 MiB streaming RSS |
| **Large 2D nonlinear arrays (`CircuitKlu`)** (Apple M6, 5 reps) | **414 ms** (10k MOS) / **469 ms** (13.8k SRAM) | `ngspice-47` KLU (`610 ms` / `1.17 s`) | **1.47×–2.49× faster e2e**, lower peak RSS (`83.4` vs `96.3 MiB`) |
| **6-family `bench-ngspice` (b1–b6)** (Apple M6, 7 reps) | **1.03×–4.69× e2e** | Faster of SPARSE 1.3 / KLU | **4.69×** vs `.sens` (**49.2×** vs FD loop); **1–8 orders tighter** |
| **ETH Ozaki-II Metal GPU FP64 (`bench-ozaki`)** (Apple M6) | **298.6 GFLOP/s** ($n = 4096$) | CPU 1T/12T `faer` FP64 | **4.89×** vs 1T CPU (`rel_err = 1.51e-15`) on zero-FP64 GPU |
| **Extracted Ibex RC decks** (2026-11-13 Xeon, 10 decks) | **4.14×–7.02× e2e** | Faster `ngspice-45` solver | **10/10 PASS**, **1.4–2.1× less peak RSS** |
| **Adjoint gradients** (`∂V/∂θ`) | **1× `LᵀUᵀ` solve** | Dense `f64` / 50-digit mpmath | **`9.33e-15`** scale-norm (`1.2e-10`–`4.3e-10` vs mpmath) |

## Documentation

- [Architecture](architecture.md)
- [Benchmark report](benchmark_report.md)
- [GPU batch report](gpu_batch_report.md)
- [ETH Ozaki-II FP64 GPU acceleration](ozaki_gpu_acceleration.md)
- [Development status](development-status.md)

## Known Limits

- **Compact foundry models & analyses**: Built-in `R`/`C`/`L`/`K`, `V`/`I`/`E`/`F`/`G`/`H`/`B`, `S`/`W`, `T`/`O`, diodes, BJT (`Q`), JFET (`J`), MESFET (`Z`), MOSFET `LEVEL=1, 2, 3, 4, 6`, `.if` blocks, `.ac`, `.noise`, and a live **OpenVAF OSDI v0.3/v0.4** runtime (`.osdi` / `--osdi`) are supported; built-in BSIM3/BSIM4/PSP103 (`LEVEL=8/14/49/54`) and `.tf`/`.pz`/`.disto`/`.sens`/`.step` remain refused loudly. Full transistor-level Ibex PDK qualification via OSDI is not yet run.
- **Deep CMOS chain transient scaling**: `b4_cmos_100` runs **1.03×** e2e (`0.78×` like-for-like analysis vs `ngspice-47` SPARSE) due to tighter adaptive LTE accuracy (`5.2×` lower waveform error).
- **GPU execution scope**: Real GPU execution currently covers NVIDIA `cuda-oxide` FP64 batched DC (`rustspice-backend-cuda-simt::batch`) and Apple Silicon Metal Ozaki-II FP64 DGEMM/ZGEMM (`rustspice-backend-metal`); wiring Ozaki-II into 3D Schur-complement / BEM solvers, CUDA-Tile execution, and WebGPU browser dispatch remain future work.
- **Flow scope**: RustSpice is not part of the timed RTL-to-GDS critical path; full crate audit and historical campaign notes live in [Development status](development-status.md).
