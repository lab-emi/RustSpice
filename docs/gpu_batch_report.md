# Batched DC operating points: CPU vs Apple Metal DF64 & NVIDIA CUDA

Updated **2026-12-22**. This page documents `rustspice bench-batch`, which times batched DC operating points across the CPU solver batch API (`Simulator::run_batch_dc_op`), the batch kernel's pure-Rust `rayon` build (`cpu_ref`), the **Apple Silicon Metal DF64 batched Newton solver** (`rustspice-backend-metal::batch_metal`), and the optional NVIDIA `cuda-oxide` FP64 PTX kernel. For single-circuit differential benchmarks against `ngspice-47`, see [Benchmark report](benchmark_report.md); for our ETH Zurich Ozaki-II FP64 emulation study, see [Ozaki-II FP64 GPU Acceleration](ozaki_gpu_acceleration.md).

## Workloads

- Circuits: the 32-diode cascade of b6 (MNA dimension 34, 390 workspace words per corner) and the 100-stage CMOS inverter chain of b4 (200 level-1 MOSFETs with their bulk junctions, MNA dimension 104, 2,016 workspace words per corner).
- Diode cascade, supply corners: `V1` swept across `1.5 V` to `5.31 V`.
- Diode cascade, Monte Carlo corners: `V1`, every resistor, and every diode `IS` varied (`97` parameters per corner).
- CMOS inverter chain, supply and input corners: `VDD` (`1.8 V` to `3.6 V`) and input (`0` to `VDD`) varied together.
- CMOS inverter chain, Monte Carlo corners: `VDD`, plus `VTO` and `KP` of every MOSFET (`402` parameters per corner).

## Method

- Times are end to end: from the `BatchCircuitInput` list to one solution vector per corner, including plan building, parameter mapping, transfers, and CPU re-solves.
- **CPU batch API**: `Simulator::run_batch_dc_op` (`rayon`, one topology clone and one full CPU solve per corner). **`cpu_ref`**: the batch kernel's CPU build (`rayon`). **CUDA**: the same kernel source compiled to PTX by `cuda-oxide`, one corner per thread, FP64.
- Differences are `max |a - b| / (1 + max(|a|, |b|))` over all corners and unknowns. Every corner the kernel does not converge is re-solved by the CPU solver and counted.

## Apple M6 Metal DF64 vs 12-Core CPU Results (2026-12-22, `macOS 27.3`, `rustc 1.100.0`)

`rustspice-backend-metal::batch_metal` compiles the batched Newton-Raphson DC solver into double-float (`df64`) Metal Shading Language with `fastMathEnabled = NO` and exact `ldexp` power-of-two dynamic exponent scaling (preventing high-gain CMOS Jacobian overflow on zero-FP64 Apple GPUs). Measured via `rustspice bench-batch --device auto` on **Apple M6** (`12` CPU cores + Apple M6 Metal GPU, `32 GiB` UMA):

| Workload | Corners | CPU batch API | `cpu_ref` (12T rayon) | **Metal DF64 GPU** (`incl. init`) | Metal Throughput | Speedup vs fastest CPU | `--device auto` | Max Rel. Diff vs `cpu_ref` | CPU Re-Solves |
| --- | ---: | ---: | ---: | ---: | ---: | --- | --- | --- | ---: |
| **32-diode supply corners** | 128 / 1,024 | 0.51 / 3.1 ms | **0.42 / 2.0 ms** | not run (CPU chosen by cost model) | — | — | `cpu` | — | **0** |
| **32-diode supply corners** | 16,384 | 45.5 ms | 27.6 ms | **`11.8 ms`** (`40.0 ms`) | **1.39M corners/s** | **2.33× vs 12T · 3.86× vs API** | `metal` | `1.0e-14` | **0** |
| **32-diode supply corners** | 131,072 | 355 ms | 221 ms | **`96.8 ms`** (`125 ms`) | **1.35M corners/s** | **2.29× vs 12T · 3.67× vs API** | `metal` | `4.5e-12` | **0** |
| **32-diode Monte Carlo** (`97` params) | 16,384 | 56.8 ms | 43.5 ms | **`27.2 ms`** (`55.4 ms`) | **603k corners/s** | **1.60× vs 12T · 2.09× vs API** | `metal` | `1.1e-14` | **0** |
| **100-stage CMOS supply/input** (`200` MOS) | 16,384 / 131,072 | 216 / 1,829 ms | **65.3 / 568 ms** | not run (CPU chosen; slower on Metal in calibration) | — | — | `cpu` | — | **0** |
| **100-stage CMOS Monte Carlo** (`402` params) | 16,384 | 394 ms | **135 ms** | not run (CPU chosen; slower on Metal in calibration) | — | — | `cpu` | — | **0** |

Under `--device auto` (default, powered directly by `rusteda-compute::device` with zero manual overrides), **all 14 workload rows route automatically according to the calibrated cost model**: small batches (`≤ 1,024` corners) and large-workspace circuits (`100`-stage CMOS, where the per-thread register/local-memory footprint makes Apple Metal slower than 12-core `cpu_ref` in forced-Metal calibration) stay on CPU without initializing a Metal device (Metal is therefore not run on those 11 rows in `--device auto` mode), while compact high-corner sweeps (`16k–131k` diode / MC corners, timed head-to-head above) automatically dispatch to **Apple Metal DF64**, with guaranteed CPU fallback if no GPU is available. Note that the `incl. init` column discloses the ~`28 ms` one-time Metal pipeline compilation cost on a fresh process.

### Prior 2026-12-05 Apple M6 12-Core CPU-Only Baseline (`cpu_ref` vs CPU API)

Measured on Apple M6 (`12` rayon threads, macOS `arm64`, median of 3 repetitions, load average `9.3 -> 12.2`; CUDA not present on macOS, so CUDA columns are not run):

| Workload | Corners | CPU batch API | `cpu_ref` (rayon) | `cpu_ref` Throughput | Max Rel. Diff (`cpu_ref` vs CPU API) | CPU Re-Solves |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| **32-diode supply corners** | 128 | 2.1 ms | **1.3 ms** | 98k corners/s | `1.5e-11` | **0** |
| **32-diode supply corners** | 1,024 | 9.4 ms | **4.4 ms** | 233k corners/s | `1.7e-11` | **0** |
| **32-diode supply corners** | 16,384 | 76.0 ms | **45.3 ms** | 362k corners/s | `1.8e-11` | **0** |
| **32-diode supply corners** | 131,072 | 569 ms | **368 ms** | **356k corners/s** | `1.8e-11` | **0** |
| **32-diode Monte Carlo** (`97` params) | 16,384 | 87.5 ms | **59.7 ms** | **274k corners/s** | `7.8e-12` | **0** |
| **100-stage CMOS supply/input** (`200` MOS) | 16,384 | 345 ms | **105 ms** | **156k corners/s** | `1.7e-9` | **0** |
| **100-stage CMOS Monte Carlo** (`402` params) | 16,384 | 554 ms | **206 ms** | **79.5k corners/s** | `1.6e-14` | **0** |

## Recorded CUDA Agreement (RTX 4090 Laptop GPU)

The last recorded CUDA run (`8f86bb4`, RTX 4090 Laptop GPU) agreed with the kernel's CPU build (`cpu_ref`) to at most `5.6e-16` (bit-for-bit on the MOSFET circuits) and with the CPU solver to at most `1.8e-9` (relative, inside its Newton tolerance). No corner needed a CPU re-solve.

## Reproduce

```sh
cargo build --release -p rustspice-cli
./target/release/rustspice bench-batch --output .work/gpu-batch.md
```

`--corners`, `--mc-corners`, `--mos-corners`, and `--mos-mc-corners` set the corner counts; `--reps` sets the repetitions. Without a usable CUDA GPU, the report states so explicitly and runs only the CPU columns.
