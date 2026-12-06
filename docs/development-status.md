# Development status

Updated **2026-12-05**. This page records the current codebase maturity audit, macOS/ARM64 portability and `ngspice-47` accuracy/performance verification of 2026-12-05, followed by the retained Linux Xeon Ibex host campaigns (2026-11-13, 2026-11-05, 2026-11-02). Use the superproject’s exact gitlinks and the repository lockfile when reproducing a run.

## Codebase audit & `ngspice-47` verification · 2026-12-05

An end-to-end engineering campaign across all **11 workspace crates** (~67.7k LOC source + ~5.5k LOC Rust integration tests) and full differential verification against black-box **`ngspice-47`** (SPARSE 1.3 and KLU) on **Apple M6** (`12` cores, `32 GiB` RAM, macOS `arm64`, `rustc 1.100.0`) closed all 16 historical static capability gaps, implemented `.ac`/`.noise` and a live OpenVAF OSDI v0.3/v0.4 runtime, added a KLU-class `CircuitSparseLu` solver tier that eliminates all `faer-nonlinear-slow` bottlenecks, and delivered a live Apple Silicon Metal GPU ETH Ozaki-II FP64 GEMM engine:

### 1. Crate maturity matrix

| Crate | LOC (src) | Status | Verified Capabilities & Honest Boundaries |
| --- | ---: | --- | --- |
| `rustspice-core` | 17,103 | **Production** | Strict SPICE parser (`.if`/`.elseif`/`.else`/`.endif`, `.param`/`.func`, `.include`/`.lib`, `.subckt PARAMS`, `.temp`/`tc1`/`tc2`, `.ic`/`uic`, `.nodeset`, `.ac`/`.noise`, `.osdi`/`.control pre_osdi`, waveforms/breakpoints, bounded diagnostics, `ResourceLimits`), 64B-aligned `DeviceSoaBuffer`, `CscMatrix`/`CscGatherTable`, extended diodes, MOSFET `LEVEL=1, 2, 3, 4 (BSIM1), 6 (Sakurai-Newton)` (`mos_models.rs`), BJT Gummel-Poon (`Q`), JFET (`J`), Statz MESFET (`Z`), behavioral `B` (forward-mode AD), switches `S`/`W`, lossless/lossy T-lines `T`/`O` (`devices_ext.rs`), `E`/`F`/`G`/`H` + `POLY(1)`, mutual `K`, `.model R`/`C`, and live **OpenVAF OSDI v0.3/v0.4 C-ABI dynamic runtime** (`osdi.rs`). |
| `rustspice-ir` | 2,445 | **Production** | SSA expression IR, forward/reverse autodiff, CSE/DCE optimization, and multi-target kernel emitters (`Rust`, `MSL`, `WGSL`, `CUDA Tile`, `CUDA PTX`), verified to `1.2e-15`–`5.2e-13` against 50-digit closed forms. |
| `rustspice-macros` | 453 | **Production** | `#[spice_device]` procedural macro synthesizing analytical Jacobians and parameter pullbacks at compile time. |
| `rustspice-backend-cpu` | 1,295 | **Production** | `pulp` SIMD (`AVX-512`/`AVX2`/`NEON`), `rayon` batch runner, `UnrolledSymbolicLu` + `CraneliftTopologyJit` (`x86_64` & `AArch64` verified). |
| `rustspice-solver` | 7,391 | **Production** | Four-tier adaptive linear solver (`CraneliftJit` / `UnrolledSymbolic`, KLU-class `CircuitSparseLu` (`klu.rs`: Kuhn/MC21 + Tarjan BTF + AMD + Gilbert-Peierls LU + zero-alloc `refactor_block`), cached `FaerSupernodal` for dense-front 3D grids, `DensePartialPivotLu`, `PCG`), damped Newton-Raphson (`pnjlim`/`fetlim`, Shamanskii, Gmin/source homotopy), adaptive LTE `.tran` (`BE -> BE -> BDF-2 -> Trapezoidal`, `FactorCache`, `O(1)` streaming rawfiles), complex sparse LU `.ac` (`ac.rs`), adjoint `.noise` ($Y(j\omega)^T \lambda = e_{\text{out}}$), batched DC, and `1× LᵀUᵀ` discrete DC adjoints. |
| `rustspice-cli` | 34,299 | **Production** (Linux & macOS) | `run` (incl. `--osdi` & binary complex AC rawfiles), `adjoint`, `codegen`, `bench-suite`, `bench-ngspice`, `bench-batch`, `bench-ozaki`. Full Linux (`/proc`, `sched_setaffinity`) & macOS (`proc_pid_rusage` `RUSAGE_INFO_V4`, `KERN_PROCARGS2`, `proc_listchildpids`, `getloadavg`, `sysctl`) parity. |
| `rustspice-backend-cuda-simt` | 1,503 | **Hybrid** | `batch.rs` + `driver.rs` + `kernels/batch_newton.ptx` implements real FP64 CUDA batched DC (verified on RTX 4090 to `5.6e-16` vs `cpu_ref`) with rayon `cpu_ref` fallback; general `ComputeBackend`/PCG trait methods run on CPU. |
| `rustspice-backend-metal` | 4,197 | **Production** (Ozaki-II + DF64 Batched DC live) | Live Apple Silicon Metal **DF64 batched DC Newton solver** (`batch_metal.rs`, `fastMathEnabled=NO` + exact `ldexp` dynamic scaling, **1.56M corners/s** / **2.64×** vs 12T CPU / **4.99×** vs CPU API, `0` fallbacks, `8.9e-15`–`1.2e-12` err) and **fused multi-modulus Barrett Ozaki-II** FP64 DGEMM (`metal_gpu.rs`, **`672.0 GFLOP/s`** / **1.81×** vs 12T CPU at $n = 4096$, `1.51e-15` err) + Complex 3M ZGEMM (`15.25 ms` at $n = 1024$) over zero-copy UMA buffers. |
| `rustspice-backend-cuda-tile` | 156 | **Prototype** | `libcuda` driver probe + CUDA tile kernel source generation; execution delegates to `CpuSimdBackend` + `rayon`. |
| `rustspice-backend-wasm` | 93 | **Prototype** | WGSL `df64` shader generation; execution dispatches on CPU between `CpuSimdBackend` and software `Df64`. |
| `rustspice-py` | 275 | **Optional adapter** | `PyO3` + `DLPack` (`DLManagedTensor`) bridge for `PyTorch` / Apple `MLX`; isolated from core Rust crates. |

### 2. Verification & benchmark results (2026-12-05, Apple M6 vs `ngspice-47`)

- **Rust tests & lints**: **435 / 435 PASS** across the 10 non-Python crates (`cargo test --workspace --exclude rustspice-py`, including 33 end-to-end `ngspice-47` harness integration tests, 6 streaming rawfile tests, and live Apple M6 Metal GPU Ozaki-II verification); `cargo fmt --check` and `cargo clippy --workspace --exclude rustspice-py --all-targets -- -D warnings` pass with **0 warnings**.
- **951-case differential accuracy corpus (`--no-timing --no-fuzz --scale small --teeth`)**: **PASS** — **874 pass, 0 known gaps, 77 info, 0 unverified, 0 fail**, **0 blunt** (**720 / 720** mutation-sensitive). All 16 historical capability gaps, `.ac`/`.noise`, and `perf_med_diode_mesh_op_32x32` pass with sharp `--teeth`.
- **Frequency-domain & OSDI live verification**: BJT common-emitter `.ac` (`1 kHz–100 MHz`) matches `ngspice-47` to **`6.33e-10`** relative complex error; MOSFET `.noise` matches to **`1.74e-7`** relative PSD error; live `openvaf-r v24.0.2mob` compiled Verilog-A NMOS `.osdi` matches `ngspice-47` (`pre_osdi`) to **`3.25e-19 A`** in DC sweep (`27.2 µs`) and `0.11%` in transient (`0` rejected steps, `97.1 µs`).
- **Fuzzing & hostile mutants (`--seed 2 --fuzz-count 100`)**: **400 / 400 random fuzz decks PASS**; **200 / 200 hostile mutants clean (`info=200`, 0 failures, 0 panics)**.
- **Independent Python verification scripts (`benchmarks/checks/`)**: **14 / 15 PASS** (order of convergence `1.97–1.99`, adjoints `1.2e-10`–`4.3e-10` vs 50-digit mpmath, backend equivalence, IR codegen `1.2e-15`–`5.2e-13`, card-order & twin-block invariance `0` violations, KCL residual `≤ 3.98e-11 A`, `10⁹×` time-scale invariance `≤ 5.50e-12 V`, element×analysis matrix oracles `0` violations). Only the legacy fixed-step `check_conservation.py` fails its pre-adaptive constant-step trapezoid assumptions (`4.0e-5` LC energy ripple at `31.25 ps`).
- **71-case performance suite (`--group performance --reps 5`)**: **PASS (`71/71 pass`, `0 known_gap`, `0 fail`, `0 unverified`)** — **69 / 69 timed cases faster end-to-end than the faster of `ngspice-47` SPARSE/KLU (`0` losses!)**, ranging from **`1.91×` to `11.5×` e2e** (up to `15.3×` solve-only on 100k-step linear transients, `5.62×` e2e & `3.5×` less RAM on 100k parallel diodes, `3.24×` vs KLU on `15³` 3D resistor meshes, constant `2.3 MiB` streaming RSS from `10⁴` to `10⁶` steps).
- **Large 2D nonlinear MOS & SRAM arrays (`CircuitKlu`, 5 reps vs `ngspice-47` KLU)**:
  - `fam_mos_array_tran_20` (`1,204` unknowns): `370 ms` (`0.16×`) → **`17.12 ms` (`2.05×` e2e, `1.86×` solve-only)**
  - `perf_med_diode_mesh_op_32x32` (`1,026` unknowns): `28.10 ms` (`known_gap`) → **`8.00 ms` (`2.25×` e2e, `1.71×` solve-only)**
  - `fam_mos_array_tran_71` (`15,127` unknowns, `10,082` MOS): `>90 s` timeout → **`414 ms` (`1.47×` e2e, `1.37×` solve-only, `75.3` vs `83.0 MiB` RSS)**
  - `fam_sram6t_tran_32` (`5,282` unknowns, `6,144` MOS): `36–50 s` → **`205 ms` (`1.60×` e2e, `1.51×` solve-only, `40.4` vs `42.5 MiB` RSS)**
  - `fam_sram6t_tran_48` (`11,762` unknowns, `13,824` MOS): `166 s` / `605 MiB` → **`469 ms` (`2.49×` e2e, `2.51×` solve-only, `83.4` vs `96.3 MiB` RSS)** — **354× faster** and **7.3× less RAM** than before!
- **6-family `bench-ngspice` (7 reps)**: Faster end-to-end on all 6 families (**2.38×–3.47×** on b1/b2/b3, **1.03×–2.30×** on b4 CMOS chains, **4.69×** vs `.sens` / **49.2×** vs `.control` FD loop on b5 adjoints, **2.39×–2.94×** vs `.dc` / **46.6×** vs parallel launches on b6 batches), with equal or `1–8` orders tighter accuracy.
- **Batched DC (`bench-batch`, 12T CPU)** & **Apple M6 Metal GPU Ozaki-II (`bench-ozaki`, 5 reps)**: `cpu_ref` reaches **356k diode corners/s** (`368 ms` for 131k corners) and **156k CMOS corners/s** (`105 ms` for 16k corners) with `0` re-solves; native Apple M6 Metal GPU Ozaki-II reaches **`298.6` eff. FP64 GFLOP/s** (`4.89×` vs 1T CPU, `rel_err = 1.51e-15`) at $n = 4096$ and **`151.9` eff. FP64 GFLOP/s** on Complex 3M ZGEMM ($n = 1024$), with power-of-two Ruiz equilibration eliminating $10^8$ SPICE intra-row skew (`6.07e-16`, `0` extra GEMMs).

### 3. Remaining open engineering items

1. **Built-in vs OSDI foundry compact models**: BSIM3/BSIM4/PSP103 (`LEVEL=8/14/49/54`) are not built-in C ports (still refused loudly if requested as native `LEVEL`); users can now compile standard Verilog-A BSIM4/PSP103 models with `openvaf-r` and load them via `.osdi` / `--osdi` (full end-to-end PDK qualification against IHP SG13G2 PSP103 / SKY130 BSIM4 decks is the next validation milestone).
2. **Additional SPICE analyses & adjoint CLI**: `.tf`, `.pz`, `.disto`, `.sens`, and `.step` remain refused loudly, and `V`/`I` source sensitivities are not yet exposed in the CLI `adjoint` parameter list (available in the Rust API).
3. **Deep 100-stage CMOS chain transient scaling (`b4_cmos_100`)**: `1.03×` e2e / `0.78×` like-for-like analysis vs `ngspice-47` SPARSE (driven by tighter LTE accuracy taking more internal steps; `5.2×` lower waveform error and `5.7×` smaller crossing shift).
4. **GPU integration beyond batched CUDA DC & Metal Ozaki-II**: wiring the Metal Ozaki-II GEMM engine directly into large 3D Schur-complement panels / multi-RHS `.ac` / BEM solvers, plus native CUDA-Tile and WebGPU browser runtimes.

[Full 2026-12-05 benchmark & accuracy tables](benchmark_report.md) · [Batched DC report](gpu_batch_report.md) · [ETH Ozaki-II GPU study](ozaki_gpu_acceleration.md)

## Ibex host campaign · 2026-11-13

The RustEDA Ibex host campaign of 2026-11-13 (IHP SG13G2 / EZ130 with two real
SRAMs, on a 4-vCPU Intel Xeon cloud host reporting 2.10 GHz, with 15.7 GiB RAM
and no swap) ran `rustspice bench-suite` with RustSpice 0.1.0 (commit
[`71875bf`](https://github.com/lab-emi/RustSpice/commit/71875bf9a8c937fb6ada641c45f52df67f0cfa30),
built with Rust 1.100.0 instead of 1.97.1) against ngspice-45, timing both of
ngspice's direct solvers, SPARSE and KLU, with the deck builder and method of
2026-11-05. RustROAD's route changed since then (its topology controls cut the
routed DEF from about 192 thousand wire pieces to 160 thousand), so the decks,
built from the native nominal SPEF of the new final layout, differ from
2026-11-05's:

| Deck | Contents | Unknowns |
| --- | --- | ---: |
| `ibex_net_00` … `ibex_net_07` | One extracted net each, the eight largest; 7–10 sinks; 2 probes (driver and first sink) | 173–237 |
| `ibex_bulk_10` | 10 extracted nets in one deck; 8 probes, on the first 4 nets | 1,836 |
| `ibex_bulk_40` | 40 extracted nets in one deck; 8 probes, on the first 4 nets | 5,614 |

**The suite verdict is `PASS`: all 10 cases `pass` accuracy.** Read at the
nominal `k × tstep` output grid, RustSpice is closer to the tightly converged
ngspice reference than default-tolerance ngspice in 10 of 10 cases. At each
simulator's own output points (without the harness's linear resampling of
ngspice's waveform) it is closer in 6 of 10; default-tolerance ngspice is closer
on `ibex_net_00` (8.51 × 10⁻⁶ against 1.05 × 10⁻⁵), on `ibex_net_05`
(2.03 × 10⁻⁵ against 2.44 × 10⁻⁵) and on both multi-net decks (4.67 × 10⁻⁴
against 5.99 × 10⁻⁴ and 5.50 × 10⁻⁴). **RustSpice was 4.14–7.02× faster per
deck, end to end, than the faster ngspice solver, and used less memory in every
case.** The faster ngspice solver was SPARSE in every case, for both the
per-deck wall and the analysis time.

| | 8 single nets | 10 nets, 1,836 unknowns | 40 nets, 5,614 unknowns |
| --- | ---: | ---: | ---: |
| Accuracy verdict | `pass` × 8 | `pass` | `pass` |
| Error / swing, RustSpice | 5.47 × 10⁻⁶ – 2.44 × 10⁻⁵ | 5.99 × 10⁻⁴ | 5.50 × 10⁻⁴ |
| Error / swing, default-tolerance ngspice, nominal grid | 2.57–8.23 × 10⁻⁵ | 1.59 × 10⁻³ | 1.59 × 10⁻³ |
| Error / swing, default-tolerance ngspice, its own output points | 7.12 × 10⁻⁶ – 2.03 × 10⁻⁵ | 4.67 × 10⁻⁴ | 4.67 × 10⁻⁴ |
| ngspice SPARSE, median per-deck wall | 194.77–256.92 ms | 298.95 ms | 1,158.88 ms |
| ngspice KLU, median per-deck wall | 222.27–307.41 ms | 348.62 ms | 1,234.75 ms |
| RustSpice, median per-deck wall | 37.86–53.33 ms | 46.94 ms | 165.03 ms |
| Quotient, faster ngspice ÷ RustSpice, per-deck wall (median) | 4.14–5.79× | 6.37× | 7.02× |
| Quotient, faster ngspice ÷ RustSpice, analysis time only (median) | 4.85–6.79× | 8.59× | 9.50× |
| Median peak RSS, ngspice SPARSE / RustSpice | 13,716–14,060 / 6,624–6,816 KiB | 19,000 / 11,040 KiB | 31,216 / 21,664 KiB |

Accuracy is judged at the probed nodes only, against an ngspice transient
reference with `reltol=1e-6 abstol=1e-15 vntol=1e-9` and `tmax` 0.1 ps on the
single nets and 1 ps on the multi-net decks; a case passes when the maximum
error / swing of every probe is at most 2 × 10⁻³. Both errors lie above the
reference's own resampling error (`interp_floor`) in every case. Times are
medians of seven interleaved repetitions after a correctness warm-up, from one
session on one host (load average 0.5 at the start and 1.0 at the end). The
per-deck wall is each simulator's subprocess wall time (start-up, parse, setup,
solve and rawfile write); the analysis-only quotient pairs ngspice's `Total
analysis time` with RustSpice's `analysis_us`, which excludes RustSpice's parse
and compile. The suite flags the RustSpice medians of `ibex_net_03`,
`ibex_net_04`, `ibex_net_05`, `ibex_net_07` and `ibex_bulk_10` as `noisy`
(relative spread above 0.2), so the quotients hold within this session only.
Process start-up medians were 6.53 ms for ngspice and 2.33 ms for RustSpice.
Peak RSS is `VmHWM` polled while each child runs. The scope is linear RC
interconnect only: RustSpice does not implement IHP's PSP103 models, so there
is no transistor-level Ibex simulation, and RustSpice is not part of the timed
RTL-to-GDS flow.

**Against 2026-11-05 (history, not a before/after).** The 2026-11-05 section
below measured RustSpice at 4.32–5.96× end to end on other decks (198–291,
2,262 and 6,865 unknowns) and on another virtual machine (a Xeon reporting
2.80 GHz). Both changed: on this host ngspice's start-up alone took 6.53 ms
against 12.35 ms then, and RustSpice's 2.33 ms against 4.20 ms, and with the
same tools and inputs every LibreLane stage took less time (floorplan level).
The two campaigns' numbers therefore do not measure a change in RustSpice;
compare RustSpice with ngspice within each campaign.

[SPICE head-to-head](https://lab-emi.github.io/RustEDA/benchmarks/#rustspice-vs-ngspice-45-2026-11-13) ·
[Host campaign 2026-11-13](https://lab-emi.github.io/RustEDA/benchmarks/#ibex-host-campaign-2026-11-13) ·
[Method and deviations](https://lab-emi.github.io/RustEDA/benchmarks/#host-campaign-method-and-deviations-2026-11-13)

## Ibex host campaign · 2026-11-05

The RustEDA Ibex host campaign of 2026-11-05 (IHP SG13G2 / EZ130 with two real
SRAMs, on a 4-vCPU Intel Xeon cloud host with 15.7 GiB RAM and no swap) ran
`rustspice bench-suite` with RustSpice 0.1.0 (commit
[`d4d6a50`](https://github.com/lab-emi/RustSpice/commit/d4d6a5043af226643d39ecc43f9a3859e29b0cc5)) against ngspice-45, with the deck builder and method of
2026-11-02. The decks come from the native nominal SPEF of the new final layout,
whose largest nets are smaller: the eight largest single nets have 198–291
unknowns (5–10 sinks), and the two multi-net decks have 10 nets with 2,262
unknowns and 40 nets with 6,865, so they are not the decks of 2026-11-02.
**All 10 cases `pass` accuracy.** Read at the nominal `k × tstep` output grid,
RustSpice is closer to the tightly converged ngspice reference than
default-tolerance ngspice in every case; at each simulator's own output points
(without the harness's linear resampling of ngspice's waveform) it is closer in
9 of 10 cases, ngspice on `ibex_net_01` (1.03 × 10⁻⁵ against 1.33 × 10⁻⁵), and
the multi-net decks are near level (4.50 × 10⁻⁴ against 4.83 × 10⁻⁴).
**RustSpice was 4.32–5.96× faster end to end than the faster ngspice solver,
and used less memory in every case.**

| Deck | Contents | Unknowns |
| --- | --- | ---: |
| `ibex_net_00` … `ibex_net_07` | One extracted net each, the eight largest; 5–10 sinks; 2 probes (driver and first sink) | 198–291 |
| `ibex_bulk_10` | 10 extracted nets in one deck; 8 probes, on the first 4 nets | 2,262 |
| `ibex_bulk_40` | 40 extracted nets in one deck; 8 probes, on the first 4 nets | 6,865 |

| | 8 single nets | 10 nets, 2,262 unknowns | 40 nets, 6,865 unknowns |
| --- | ---: | ---: | ---: |
| Accuracy verdict | `pass` × 8 | `pass` | `pass` |
| Error / swing, RustSpice | 4.67 × 10⁻⁶ – 1.33 × 10⁻⁵ | 4.50 × 10⁻⁴ | 4.50 × 10⁻⁴ |
| Error / swing, default-tolerance ngspice, nominal grid | 2.09–6.26 × 10⁻⁵ | 1.44 × 10⁻³ | 1.44 × 10⁻³ |
| Error / swing, default-tolerance ngspice, its own output points | 6.68 × 10⁻⁶ – 1.61 × 10⁻⁵ | 4.83 × 10⁻⁴ | 4.83 × 10⁻⁴ |
| Median end to end, faster ngspice solver | 287.99–419.83 ms | 434.57 ms (SPARSE) | 1,688.21 ms (KLU) |
| Median end to end, RustSpice | 57.17–90.02 ms | 86.22 ms | 283.11 ms |
| End-to-end speedup vs the faster ngspice solver | 4.32–5.45× | 5.04× | 5.96× |
| Solve-only speedup vs the faster ngspice solver | 5.07–6.36× | 6.39× | 7.72× |
| Median peak RSS, ngspice SPARSE / RustSpice | 13,872–14,324 / 6,828–7,208 KiB | 20,488 / 12,380 KiB | 34,968 / 24,552 KiB |

Both errors lie above the reference's own resampling error (`interp_floor`) in
every case. Process start-up medians were 12.35 ms for ngspice and 4.20 ms for
RustSpice. Peak RSS is `VmHWM` polled while each child runs. The method, scope
and limits are those of 2026-11-02 below.

[SPICE head-to-head](https://lab-emi.github.io/RustEDA/benchmarks/#rustspice-vs-ngspice-45-2026-11-05) ·
[Host campaign 2026-11-05](https://lab-emi.github.io/RustEDA/benchmarks/#ibex-host-campaign-2026-11-05)

## Ibex host campaign · 2026-11-02

The RustEDA host campaign reran Ibex with two real SRAMs on IHP SG13G2 / EZ130
on a 4-vCPU Intel Xeon cloud host (15.7 GiB RAM, no swap). Its SPICE
head-to-head ran `rustspice bench-suite` with RustSpice 0.1.0 at commit
[`cc2426f`](https://github.com/lab-emi/RustSpice/commit/cc2426f3e6cbb1ad05843b22a71632f118f62ddc)
(release build, the source described below) against ngspice-45 from nixpkgs,
timing both of ngspice's direct solvers, SPARSE (its default) and KLU.

**Scope: linear RC interconnect only.** IHP SG13G2 transistors use PSP103
models, which RustSpice does not implement, so no transistor-level Ibex
simulation was run. The decks are built from the native nominal SPEF of the
final RustEDA Ibex layout. Each deck drives real nets with a Thevenin ramp,
keeps the extracted resistors (resistances floored at a small minimum) and
positive capacitors with coupling capacitance grounded, and adds a fixed load
capacitance at each sink pin:

| Deck | Contents | Unknowns |
| --- | --- | ---: |
| `ibex_net_00` … `ibex_net_07` | One extracted net each, the eight largest; 3–10 sinks; 2 probes (driver and first sink) | 548–649 |
| `ibex_bulk_10` | 10 extracted nets in one deck; 8 probes, on the first 4 nets | 5,843 |
| `ibex_bulk_40` | 40 extracted nets in one deck; 8 probes, on the first 4 nets | 20,023 |

Accuracy is judged at the probed nodes only, against a tightly converged ngspice
transient reference (`reltol=1e-6 abstol=1e-15 vntol=1e-9`, `tmax = 2 ps`); a
case passes when the maximum error / swing of every probe is at most
2 × 10⁻³ (set in each deck; the suite default is 5 × 10⁻³). The reference's
2 ps maximum step is coarser than the single-net decks' output grid: 3,021
reference rows against 6,001 RustSpice rows. Default-tolerance ngspice is
scored against the same reference. Timing uses the correctness run
as warm-up, then seven interleaved repetitions in rotating order; every
repetition completed and no end-to-end or solve series is `noisy`
(stddev / median > 0.2); some RustSpice parse/compile/setup and ngspice
setup/overhead sub-series are flagged noisy. Speedup
is median ngspice / median RustSpice against the faster ngspice solver for that
metric.

| | 8 single nets | 10 nets, 5,843 unknowns | 40 nets, 20,023 unknowns |
| --- | ---: | ---: | ---: |
| Accuracy verdict | `pass` × 8 | `pass` | `pass` |
| Error / swing, RustSpice | 0.90–2.12 × 10⁻⁴ | 7.90 × 10⁻⁴ | 7.68 × 10⁻⁴ |
| Error / swing, default-tolerance ngspice | 0.66–1.59 × 10⁻⁴ | 1.62 × 10⁻³ | 1.69 × 10⁻³ |
| Reference resampling floor (`interp_floor`) | 1.96–4.22 × 10⁻⁴ | 2.93 × 10⁻⁴ | 4.63 × 10⁻⁴ |
| Median end to end, ngspice SPARSE | 534.33–618.43 ms | 1,107.13 ms | 4,072.28 ms |
| Median end to end, ngspice KLU | 630.54–727.85 ms | 1,203.12 ms | 4,097.51 ms |
| Median end to end, RustSpice | 136.28–161.45 ms | 196.78 ms | 704.24 ms |
| Median solve, ngspice SPARSE | 522.67–604.48 ms | 1,040.85 ms | 3,821.68 ms |
| Median solve, ngspice KLU | 616.70–714.24 ms | 1,137.76 ms | 3,885.93 ms |
| Median solve, RustSpice | 106.52–126.09 ms | 134.53 ms | 488.71 ms |
| End-to-end speedup vs the faster ngspice solver | 3.68–4.18× | 5.63× | 5.78× |
| Solve-only speedup vs the faster ngspice solver | 4.60–5.14× | 7.74× | 7.82× |
| Median peak RSS, ngspice SPARSE | 15,404–15,708 KiB | 30,724 KiB | 71,608 KiB |
| Median peak RSS, ngspice KLU | 15,536–15,784 KiB | 31,800 KiB | 75,680 KiB |
| Median peak RSS, RustSpice | 33,728–38,416 KiB | 46,232 KiB | 144,152 KiB |

**The suite verdict is `PASS`: 10 of 10 cases pass, and RustSpice was 3.68–5.78×
faster end to end than the faster ngspice solver**, which was SPARSE in every
case for both metrics. RustSpice's worst probe used 39 % of the tolerance. On
the single nets default-tolerance ngspice's measured error is lower, but both
errors are below the suite's estimate of the reference's own
linear-resampling error (`interp_floor`), so the difference is not resolved;
on the two multi-net decks both errors exceed that estimate and RustSpice is
closer. RustSpice used more memory than
ngspice in every case.

End to end is the subprocess wall time: start-up, parse, setup, solve and
rawfile write. Solve is ngspice's `Total analysis time` and RustSpice's
`--stats` `analysis_us`, which excludes RustSpice's parse and compile (the
Cranelift JIT / symbolic LU build): 2.73–3.31 ms on the single nets, 31.25 ms
and 96.40 ms on the multi-net decks. Peak RSS is `VmHWM` polled while each child
runs. Process start-up medians over 15 repetitions are 6.77 ms for ngspice and
2.47 ms for RustSpice. All values come from one session on one shared host
(load average 0.4 at start, 1.0 at end); ratios are comparable only within it.

This host's ngspice is ngspice-45; the retained differential suite below and
the [benchmark method](benchmark_report.md) cite ngspice-47. RustSpice is not
part of the timed RTL-to-GDS flow, so it contributes no end-to-end flow time.

[SPICE head-to-head](https://lab-emi.github.io/RustEDA/benchmarks/#rustspice-vs-ngspice-45) ·
[Host campaign method and deviations](https://lab-emi.github.io/RustEDA/benchmarks/#host-campaign-method-and-deviations) ·
[Benchmark method](benchmark_report.md)

## Adaptive simulation and bounded device kernels (historical baseline note)

The pre-2026-12-05 retained ngspice-47 accuracy baseline (superseded by the zero-gap 2026-12-05 campaign above) recorded 857 passing, 16 documented gaps, 77 informational and one unverified case out of 951, with 400 random decks and 200 hostile inputs recorded separately. RustSpice is not timed in Ibex RTL-to-GDS and has no flow-level speedup claim; its Ibex measurement remains the linear RC head-to-head above (transistor-level PDK decks can now load OpenVAF-compiled `.osdi` compact models, pending full Ibex PDK qualification). The benchmark command writes its report outside published documentation unless an output is explicit.

[Whole-flow evidence and measurement scope](https://lab-emi.github.io/RustEDA/benchmarks/) ·
[RustEDA engine status](https://lab-emi.github.io/RustEDA/engine-status/)
