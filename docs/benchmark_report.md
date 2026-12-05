# Benchmarks & Accuracy Verification: RustSpice vs. ngspice-47

Updated **2026-12-05**. This page publishes the full accuracy verification and performance benchmark campaign of **RustSpice 0.1.0** against **ngspice-47** (compiled with KLU; both **SPARSE 1.3** and **KLU** timed per metric) on an **Apple M6** host (`12` cores, `32 GiB` RAM, macOS `arm64`, `rustc 1.100.0`), alongside the retained Linux Xeon **Ibex RC interconnect** campaigns (2026-11-13 / 11-05 / 11-02), our [ETH Zurich Ozaki-II FP64 GPU Acceleration Study](ozaki_gpu_acceleration.md), and exact reproduction instructions.

> **Fairness & comparability rule**: Absolute timings belong strictly to the host and load recorded for each session. Compare ratios *within* a single report, never across different hosts or sessions. Every remaining limitation and trade-off is reported alongside the wins.

---

## 1. Accuracy & Robustness Verification Summary (2026-12-05, `ngspice-47`)

All verification suites ran against black-box `ngspice-47` (`reltol=1e-9 vntol=1e-12 abstol=1e-15` for `.op`/`.dc`; `reltol=1e-6 abstol=1e-15 vntol=1e-9 tmax=tstep/20` for `.tran`) and independent high-precision / analytical oracles:

| Verification Suite | Scope | Result | Key Metrics / Notes |
| --- | --- | --- | --- |
| **Cargo workspace tests** | 10 Rust crates (excl. `rustspice-py`) | **435 / 435 PASS** | `rustspice-core` 54, `rustspice-ir` 3, `rustspice-solver` 72, `rustspice-cli` 302 (incl. 33 end-to-end `ngspice-47` harness tests & 6 streaming rawfile tests), `rustspice-backend-metal` 4 (incl. live Apple M6 Metal GPU Ozaki-II); `cargo clippy --all-targets -- -D warnings` clean (`0` warnings) |
| **`bench-suite` static + small corpus (`--teeth`)** | 951 cases (`capability` 378, `accuracy` 207, `robustness` 295, `performance` 71) | **PASS** (**874 pass**, **0 known gaps**, 77 info, **0 fail**, **0 unverified**) | `--teeth` 5% element-mutation audit: **720 ok, 0 blunt**, 26 skipped, 205 n/a; all 16 historical static capability gaps (`.if`, `Q`/`J`/`Z`/`B`/`S`/`W`/`T`/`O`, MOS `LEVEL=2/3/4/6`), `.ac`/`.noise`, and `perf_med_diode_mesh_op_32x32` pass cleanly |
| **Frequency-domain `.ac` & `.noise`** | `cap_lang_ana_ac`, `cap_lang_ana_noise` + nonlinear BJT `.ac` & MOSFET `.noise` (`1 kHz–100 MHz`) | **PASS** (`--teeth` sharp) | BJT common-emitter `.ac` max rel. complex error **`6.33e-10`** vs `ngspice-47`; MOSFET common-source `.noise` max rel. error **`1.74e-7`** on both `onoise_spectrum` & `inoise_spectrum` |
| **OpenVAF OSDI v0.3/v0.4 runtime** | Live `openvaf-r v24.0.2mob` Verilog-A NMOS `.osdi` vs `ngspice-47` (`pre_osdi`) | **PASS** | DC sweep max diff **`3.25e-19 A`** (`27.2 µs` on `CraneliftJit`); transient (`cg=1p`) `0` rejected steps (`97.1 µs`), `0.11%` vs default-step `ngspice-47` |
| **Seeded random fuzzer (`--seed 2`)** | 400 generated linear, RC, diode & CMOS decks | **400 / 400 PASS** | 0 fail, 0 panic, 0 timeout |
| **Hostile deck mutator (`--seed 2`)** | 200 syntax/BOM/NUL/resource-bomb mutants | **200 / 200 clean (`info`)** | 0 fail, 0 panic, 0 unbounded allocations (`ResourceLimits` enforced) |
| **Convergence order (`check_order_convergence.py`)** | RLC sine, diode rectifier, LC free ring, L1 CMOS inverter | **PASS** | Measured temporal order **1.97–1.99** vs `scipy` DOP853/Radau oracles (`4e-12`–`7e-11` self-agreement) |
| **Discrete adjoints (`check_adjoint_fd.py`)** | 4 diode/MOS/ladder decks + CLI surface (17 checks) | **PASS** (0 unexpected fail) | Worst rel error **`1.2e-10`–`4.3e-10`** vs 50-digit `mpmath` oracle (`2.5e-10`–`3.9e-9` vs ngspice Richardson FD); 1 known CLI gap (`V`/`I` sources not listed in CLI `adjoint`) |
| **Multi-backend equivalence (`check_backend_equiv.py`)** | `cpu`, `metal`, `cuda-tile`, `cuda-simt`, `wasm` (74 checks) | **PASS** (0 unexpected fail) | `metal` `df64` matches `cpu` to `2.9e-15`–`1.8e-14`; bit-identical `cpu` across repeats and `RAYON_NUM_THREADS=1/8` |
| **IR codegen kernels (`check_codegen_kernels.py --no-gpu`)** | `diode`, `mosfet-l1`, `mosfet-ekv` across Rust/MSL/WGSL/CUDA (22 checks) | **PASS** (0 fail) | Value & derivative rel error **`1.2e-15`–`5.2e-13`** vs 50-digit closed forms; `1.0e-14 A`–`1.9e-12` vs tight `ngspice-47` |
| **Card-order & twin-block invariance** | Shuffled RC/LC/CMOS/mesh decks (`8` seeds each) | **PASS** (`0` violations) | Twin blocks bit-identical (`0.0e0` max diff vs ngspice `4.3e-16`) |
| **Reference-free physics & cross-matrix checks** | 9 Python scripts (`reference_free_relations` + `element_analysis_matrix_holes`) | **9 / 9 PASS** (`0` violations) | KCL residual `≤ 3.98e-11 A` (16×16 diode mesh); `10⁹×` time-scale invariance `≤ 5.50e-12 V`; order `1.94–2.00`¹ |

¹ The legacy fixed-step script `check_conservation.py` (written before adaptive LTE step control and `BE -> BE -> BDF-2 -> Trapezoidal` breakpoint restarts) reports expected `O(h²)` LC energy ripple (`4.0e-5` at `h = 31.25 ps`) and `24×` smaller period error than fixed-step trapezoid at `h = 1 ns`.

---

## 2. Six-Family Head-to-Head (`rustspice bench-ngspice`, Apple M6 vs `ngspice-47`)

Run with `./target/release/rustspice bench-ngspice --reps 7` on Apple M6 (`12` threads, load average `3.7 -> 3.6`, scratch on system temp dir, unpinned). Process start-up floors (15 interleaved reps on a trivial `.op` deck): **RustSpice `3.30 ms`** (min `2.79 ms`) vs **`ngspice-47` SPARSE `9.08 ms`** (min `7.98 ms`) and **KLU `9.15 ms`** (min `7.96 ms`). Headline speedup divides the faster ngspice solver's end-to-end median wall time by RustSpice's end-to-end median wall time.

| Family & Legacy Size | RustSpice e2e | Faster `ngspice-47` e2e | e2e Speedup (median / min) | Like-for-Like Analysis (`compile + analysis`) | Peak RSS (RS / ng) | Accuracy vs Independent Oracle or Tight Ref (RS / ng default) | Notes & Qualifiers |
| --- | ---: | ---: | ---: | ---: | ---: | --- | --- |
| **b1** DC ladder (`5,000` stages, `5,002` unknowns) | **11.05 ms** | 28.98 ms (SPARSE) | **2.62×** (`2.69×`) | `0.93×` (`26.6×` solve-only) | **13.1** / 20.0 MiB | **`1.91e-13`** / `1.93e-13 V` (exact recursion) | Flat ladder: **2.80×** e2e (`9.24` vs `25.85 ms`); `500`–`2k` stages: **2.74×–2.85×** |
| **b2** RC line `.tran 10p 5n` (`2,000` stages, `4,000` elems) | **21.35 ms** | 74.07 ms (SPARSE) | **3.47×** (`3.43×`) | **3.90×** (`4.22×` solve-only) | **7.7** / 14.0 MiB | **`2.01e-4`** / `1.65e-3` norm. (**8.2× tighter**) | At `tstep=1p` (`500` stages): **4.48×** e2e (`36.40` vs `163 ms`, `5.52e-4` vs `1.50e-3`) |
| **b3** Diode cascade `.dc` (`64` diodes, `201` pts) | **4.06 ms** | 9.65 ms (SPARSE) | **2.38×** (`2.47×`) | **1.47×** (`1.65×` solve-only) | **2.9** / 10.2 MiB | **`5.89e-11`** / `5.44e-5 V` (**9.2×10⁵× tighter**) | `16`/`32` diodes: **2.83× / 2.50×** e2e |
| **b4** CMOS inverter chain `.tran 5p 2n` (`100` stages, `200` MOS) | **26.23 ms** | 27.07 ms (SPARSE) | **1.03×** (`1.02×`) | **`0.78×`** (`0.79×` solve-only) | **3.7** / 10.6 MiB | **`7.40e-2`** / `3.86e-1` norm. (**5.2× tighter**; `1.60` vs `9.10 ps` crossing) | `25`/`50` stages: **2.30× / 1.70×** e2e (**1.64× / 1.22×** L4L); tighter accuracy requires more internal steps (scaling exp `1.60` vs `1.07`) |
| **b5** Adjoint sensitivity (`200` params, `100`-stage ladder) | **3.29 ms** | 15.44 ms (`.sens` SPARSE) | **4.69×** vs `.sens` (**49.2×** vs FD loop) | `133 µs` vs `6.99 ms` (`52.6×`) | — | **`9.33e-15`** / `1.00e-6` (scale-norm. vs `f64` oracle) | `.sens` computes `4,805` vectors (`24×` extra); vs `ngspice` `.control` FD loop (`162 ms`): **49.2×** (`52.7×` KLU); vs `400` central-FD launches (`3.35 s`): **1,017×** |
| **b6** Batch PVT corners (`128` corners, `32`-diode cascade) | **3.82 ms** (12T batch)<br>**3.10 ms** (`.dc`) | 9.13 ms (`.dc` KLU) | **2.39×** batch (**2.94×** `.dc`) | `963 µs` / `409 µs` vs `900 µs` | — | **`2.47e-11`** / `1.63e-5 V` (dense Newton oracle) | vs `.control` loop (`20.61 ms`): **5.40×**; vs `12`-worker parallel launches (`178 ms`): **46.6×**; vs seq launches (`1.09 s`): **285×** |

---

## 3. 71-Case Performance Suite & Large Nonlinear Arrays (`bench-suite`, Apple M6 vs `ngspice-47`)

Run with `./target/release/rustspice bench-suite --group performance --no-fuzz --scale small --reps 5 --case-timeout 60 --max-rss-mib 4096` (load average `8.1 -> 3.6`, process start-up floor `2.79 vs 8.30 ms`). **Verdict: `PASS` (`71 pass`, `0 known_gap`, `0 fail`, `0 unverified`).**

Out of **69 timed cases** (2 decks have `timing=no`), RustSpice is **faster end-to-end than the faster of `ngspice-47` SPARSE and KLU in ALL 69 of 69 cases (`0` losses!)** — ranging from **`1.91×` to `11.5×` end-to-end** (and up to `15.3×` solve-only on 100k-step linear transients and `53.9×` solve-only on small DC OPs), while maintaining flat **`2.3 MiB` streaming RSS** across `10⁴`–`10⁶` transient steps (`O(1)` memory) and **`3.5×` less RAM** (`78.7` vs `278.8 MiB`) on 100,000 parallel diodes.

### Closure of the 2D Nonlinear `FaerSupernodal` Bottleneck (`CircuitSparseLu` vs `ngspice-47` KLU)

Replacing repeated `FaerSupernodal` numeric factorizations on 2D nonlinear matrices with our clean-room KLU-class **`CircuitSparseLu`** tier (Kuhn/MC21 maximum transversal + Tarjan BTF + per-block AMD + left-looking Gilbert-Peierls LU + zero-allocation pivot-reusing `refactor_block`) eliminated every `faer-nonlinear-slow` gap — turning previously `0.16×` and `>90 s`–`166 s` timeouts into **1.47×–2.82× wins over `ngspice-47` KLU** with lower peak memory:

| Nonlinear 2D Circuit & Scale | Unknowns (Devices) | Old RustSpice (`FaerSupernodal`) | **New RustSpice (`CircuitKlu`)** | **`ngspice-47` KLU** | **New Speedup (e2e / solve)** | Peak RSS (RS / KLU) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `perf_med_diode_mesh_op_32x32` (`small`) | 1,026 (2,048 D) | 28.10 ms (`known_gap`, `0.47×` solve) | **8.00 ms** / 2.53 ms | 18.00 ms / 4.31 ms | **2.25× / 1.71×** | **6.8** / 8.8 MiB |
| `perf_med_mos_array_op_20x20` (`small`) | 1,204 (800 MOS) | 15.22 ms (`1.25×` solve) | **6.28 ms** / 895 µs | 17.71 ms / 4.52 ms | **2.82× / 5.05×** | **6.9** / 7.7 MiB |
| `fam_mos_array_tran_20` (`small`) | 1,204 (800 MOS) | 370 ms (`0.16×` / `0.09×`) | **17.12 ms** / 10.68 ms | 35.17 ms / 19.84 ms | **2.05× / 1.86×** | **8.5** / 8.8 MiB |
| `fam_mos_array_tran_71` (`large`) | 15,127 (10,082 MOS) | `>90 s` timeout (`known_gap`) | **414 ms** / 375 ms | 610 ms / 515 ms | **1.47× / 1.37×** | **75.3** / 83.0 MiB |
| `fam_sram6t_tran_16` (`large`) | 1,362 (1,536 MOS) | — | **47.85 ms** / 39.61 ms | 70.75 ms / 51.13 ms | **1.48× / 1.29×** | 12.3 / 12.2 MiB |
| `fam_sram6t_tran_24` (`large`) | 3,002 (3,456 MOS) | — | **112 ms** / 98.19 ms | 165 ms / 132 ms | **1.47× / 1.34×** | 25.0 / 23.4 MiB |
| `fam_sram6t_tran_32` (`large`) | 5,282 (6,144 MOS) | 36–50 s (`known_gap`) | **205 ms** / 183 ms | 328 ms / 276 ms | **1.60× / 1.51×** | **40.4** / 42.5 MiB |
| `fam_sram6t_tran_48` (`large`) | 11,762 (13,824 MOS) | 166 s / 605 MiB (`known_gap`) | **469 ms** / 423 ms | 1.17 s / 1.06 s | **2.49× / 2.51×** | **83.4** / 96.3 MiB |

Across the 5-point `fam_sram6t_tran` ladder (`n = 8, 16, 24, 32, 48`, load `3.5 -> 3.7`, 5 reps), RustSpice scales tighter than `ngspice-47` KLU on every axis: solve exponent **`1.20` (`R²=0.996`) vs KLU `1.25` (`R²=0.988`)**, e2e exponent **`1.06` (`R²=1.000`) vs KLU `1.09`**, and peak RSS exponent **`0.80` (`R²=0.994`) vs KLU `0.82`**. Dense-front 3D resistor grids (`max_block_dim ≥ 400 && avg_offdiag_deg ≥ 5.0`) stay routed to `FaerSupernodal`, preserving **`3.24×` e2e / `4.84×` solve-only** on `perf_scal_mesh3d_dc_n15`.

### Representative Results Across All Performance Classes (`--group performance`, 5 reps)

| Circuit Class & Case | Size (Unknowns / Steps) | RustSpice e2e | Faster `ngspice-47` e2e | e2e Speedup | Solve-Only Speedup | Peak RSS (RS / ng) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| **Linear tran (1M steps)** `perf_lin_rc_sine_1e6` | 3 / 10⁶ | **87.03 ms** | 1.00 s (SPARSE) | **11.5×** | **14.8×** | **2.6** / 3.1 MiB |
| **Linear tran (100k steps)** `perf_lin_rlc_pulse_1e5` | 5 / 10⁵ | **13.11 ms** | 127 ms (SPARSE) | **9.68×** | **15.3×** | **2.9** / 3.0 MiB |
| **Linear tran (100k steps)** `perf_lin_lc_tank_sine_1e5` | 5 / 10⁵ | **14.27 ms** | 128 ms (SPARSE) | **8.99×** | **13.9×** | **2.9** / 3.0 MiB |
| **Linear tran (100k steps)** `perf_lin_butter5_step_1e5` | 7 / 10⁵ | **16.70 ms** | 136 ms (SPARSE) | **8.12×** | **11.2×** | **2.8** / 3.1 MiB |
| **Output-heavy RC mesh** `perf_out_rc_mesh8x8_pulse_5e4` | 66 / 5×10⁴ | **50.66 ms** | 392 ms (SPARSE) | **7.73×** | **8.90×** | **3.0** / 3.2 MiB |
| **10-stage RC tran (1M steps)** `perf_scal_tran_len_rc_ladder10_1e6` | 12 / 10⁶ | **201 ms** | 1.38 s (SPARSE) | **6.86×** | **7.95×** | **2.3** / 3.1 MiB |
| **2D RC mesh tran** `perf_med_rc_mesh_tran_12x12` | 146 / 2,000 | **8.53 ms** | 52.53 ms (KLU) | **6.16×** | **9.82×** | 3.9 / 3.8 MiB |
| **100k parallel diodes DC** `perf_scal_parallel_diodes_dc_n100000` | 100,000 diodes | **245 ms** | 1.38 s (KLU) | **5.62×** | **6.00×** | **78.7** / 278.8 MiB |
| **60-stage RC tran (100k)** `perf_lin_rc_ladder60_pulse_1e5` | 62 / 10⁵ | **81.66 ms** | 419 ms (SPARSE) | **5.13×** | **5.80×** | **2.6** / 3.2 MiB |
| **Nonlinear diode rect tran** `perf_nl_diode_rect_rc_tran` | 3 / 5×10⁴ | **12.08 ms** | 61.45 ms (SPARSE) | **5.09×** | **6.72×** | **2.5** / 3.1 MiB |
| **Linear DC sweep (8k pts)** `perf_dc_lin_ladder20_8k` | 22 / 8,193 | **4.18 ms** | 21.21 ms (SPARSE) | **5.07×** | **15.6×** | 4.2 / **3.1** MiB |
| **200-stage RC tran (20k)** `perf_med_rc_ladder200_pulse_2e4` | 202 / 2×10⁴ | **53.97 ms** | 259 ms (SPARSE) | **4.80×** | **5.50×** | **3.1** / 3.5 MiB |
| **NMOS CS amp sine (50k)** `perf_nl_cs_amp_sine_5e4` | 5 / 5×10⁴ | **14.42 ms** | 66.37 ms (SPARSE) | **4.60×** | **5.79×** | **2.9** / 3.1 MiB |
| **5-stage CMOS tran (100k)** `perf_nl_inv_chain5_tran_1e5` | 9 / 10⁵ | **55.33 ms** | 232 ms (SPARSE) | **4.20×** | **4.47×** | **2.5** / 3.1 MiB |
| **Diode-clamped ladder (1M)** `perf_scal_tran_len_diode_clamp_ladder5_1e6` | 7 / 10⁶ | **432 ms** | 1.45 s (SPARSE) | **3.36×** | **3.52×** | **2.3** / 3.1 MiB |
| **3D resistor mesh `15³` DC** `perf_scal_mesh3d_dc_n15` | 3,376 | **23.79 ms** | 77.00 ms (KLU) | **3.24×** | **4.84×** | 28.6 / **27.4** MiB |
| **3D resistor mesh `11³` DC** `perf_scal_mesh3d_dc_n11` | 1,332 | **9.44 ms** | 25.55 ms (KLU) | **2.71×** (`18.9×` SPARSE) | **5.02×** | 12.1 / **11.3** MiB |
| **8×8 6T SRAM array (384 MOS)** `fam_sram6t_op_8` / `tran_8` | 362 | **4.38 / 11.12 ms** | 12.05 / 23.21 ms | **2.75× / 2.09×** | **16.8× / 1.82×** | 5.2–5.3 / 4.8–5.6 MiB |
| **12×12 diode RC mesh tran** `perf_med_diode_mesh_tran_12x12` | 146 / 2,000 | **32.83 ms** | 75.70 ms (KLU) | **2.31×** | **2.33×** | **4.1** / 4.2 MiB |
| **50-stage CMOS chain tran** `perf_med_cmos_chain_tran_50` | 54 | **153 ms** | 312 ms (SPARSE) | **2.05×** | **2.06×** | **3.1** / 3.4 MiB |

### Scaling Exponents (Log-Log Least-Squares Fits)

| Scaling Family | Metric | RustSpice Exponent | `ngspice-47` SPARSE | `ngspice-47` KLU | Observation |
| --- | --- | ---: | ---: | ---: | --- |
| `perf_scal_parallel_diodes_dc` (`1k`–`100k` diodes) | solve / e2e / RSS | **0.95 / 0.79 / 0.68** | 1.31 / 1.02 / 0.82 | 1.27 / 1.01 / 0.83 | SoA SIMD stays sub-linear to linear (`0.81 KiB/diode` at 100k) |
| `perf_scal_mesh3d_dc` (`8³`, `11³`, `15³`) | solve / e2e / RSS | **1.08 / 0.71 / 0.88** | n/a | 1.66 / 0.92 / 0.80 | `8.72 KiB/unknown` at `15³` (`3,376` unknowns, `FaerSupernodal`) |
| `fam_sram6t_tran` (`8²`–`48²`, 5 pts up to 13,824 MOS) | solve / e2e / RSS | **1.20 / 1.06 / 0.80** | n/a | 1.25 / 1.09 / 0.82 | `CircuitKlu` outperforms KLU on solve, wall, and RAM scaling |
| `perf_scal_tran_len_rc_ladder10` (`10⁴`–`10⁶` steps) | solve / e2e / RSS | **1.00 / 0.79 / 0.00** | 0.99 / 0.89 / 0.00 | 0.99 / 0.90 / 0.00 | Constant `2.3 MiB` streaming memory across 100× longer runs |
| `perf_scal_tran_len_diode_clamp_ladder5` (`10⁴`–`10⁶`) | solve / e2e / RSS | **1.00 / 0.88 / 0.00** | 0.99 / 0.90 / 0.00 | 0.99 / 0.90 / 0.00 | Constant `2.3 MiB` streaming memory on nonlinear transient |

### Remaining Performance Trade-Offs

- **`b4_cmos_100`** (`bench-ngspice` 100-stage CMOS chain transient, `UnrolledSymbolic>CircuitKlu`): faster end-to-end (**`1.03×`**, `26.23` vs `27.07 ms`) at **`5.2×` tighter** waveform error (`7.40e-2` vs `3.86e-1`, `1.60` vs `9.10 ps` crossing shift), while analysis-only time (`22.38` vs `17.61 ms`, `0.78×` like-for-like) reflects the extra internal adaptive steps taken to achieve that accuracy (scaling exponent `1.60` vs `1.07`).

---

## 4. ETH Zurich Ozaki-II FP64 GPU Acceleration (Apple M6 Metal GPU)

Implementing ETH Zurich's Ozaki Scheme II (`arXiv:2609.37693v1`) natively in `rustspice-backend-metal::{ozaki, metal_gpu}` (using bit-exact `MPSMatrixMultiplication` `FP16 -> FP32` + a GPU `U192 -> IEEE-754 f64` CRT compute shader over zero-copy UMA memory) achieves full **`4.88e-16`–`1.51e-15`** FP64 accuracy on the Apple M6 GPU (which has **zero native FP64 hardware**):

- **Real FP64 DGEMM (`bench-ozaki --reps 5`)**: crosses over single-threaded CPU `faer` FP64 at **$n \approx 600$**, reaching **`114.3` GFLOP/s (`1.85×` vs 1T)** at $n = 1024$, **`204.1` GFLOP/s (`3.31×`)** at $n = 2048$, and **`298.6` GFLOP/s (`4.89×` vs 1T / `0.81×` vs 12T)** at $n = 4096$ (`460.34 ms`, CRT overhead only `3.1%`).
- **Complex 3M Gauss ZGEMM ($n = 1024$)**: **`56.54 ms` (`151.9` eff. FP64 GFLOP/s, `err = 1.14e-15`)**.
- **SPICE $10^8$ intra-row skew (`n = 64`)**: exact power-of-two Ruiz equilibration ($D_r A D_c$) recovers **`6.07e-16`** precision with **zero extra GEMMs** (vs `7.59e-9` unscaled `INT8-16`).
- **Honest SPICE architectural fit**: strong fit for dense 3D Schur-complement fronts ($n \ge 512$), multi-RHS `.ac`/RF Harmonic Balance, and BEM/PEEC extraction; small sparse SPICE matrices remain strictly faster on CPU (`CraneliftJit` + `CircuitKlu`). See [Ozaki-II FP64 GPU Acceleration Study](ozaki_gpu_acceleration.md).

---

## 5. Retained Linux Xeon Ibex RC Interconnect Campaigns (2026-11-02 – 2026-11-13)

RustEDA's published Ibex RTL-to-GDS host campaigns on IHP SG13G2 / EZ130 (4-vCPU Intel Xeon cloud host, Linux, `ngspice-45`) benchmarked RustSpice on extracted linear RC networks from the final routed Ibex SPEF (no transistor-level Ibex campaign has yet been run):

- **2026-11-13 campaign** (10 decks: 8 single nets of `173–237` unknowns, 10-net `1,836`, 40-net `5,614`): **10/10 PASS**, **4.14–7.02× faster** end-to-end than the faster `ngspice-45` solver (SPARSE in every case), **4.85–9.50×** analysis-only, **1.4–2.1× less peak RSS** (`21.2` vs `30.5 MiB` on 40 nets); closer to the tight reference than default ngspice in **10/10** on the nominal grid (`6/10` at each tool's own output points); some medians flagged `noisy` ([details](development-status.md#ibex-host-campaign-2026-11-13), [RustEDA benchmarks](https://lab-emi.github.io/RustEDA/benchmarks/#rustspice-vs-ngspice-45-2026-11-13)).
- **2026-11-05 campaign** (10 decks: `198–291`, `2,262`, `6,865` unknowns on Xeon 2.80 GHz): **10/10 PASS**, **4.32–5.96× faster** end-to-end, lower peak RSS in every case ([details](development-status.md#ibex-host-campaign-2026-11-05)).
- **2026-11-02 campaign** (10 decks: `548–649`, `5,843`, `20,023` unknowns): **10/10 PASS**, **3.68–5.78× faster** end-to-end, higher peak RSS before streaming rawfile (`e8be1cf`) landed ([details](development-status.md#ibex-host-campaign-2026-11-02)).

---

## 6. Method & Reproduction

- **Simulators**: `ngspice-47` is invoked strictly as a black-box executable (`ngspice -b -r`) and timed with both direct solvers: **SPARSE 1.3** (default) and **KLU** (`.options klu`). Headline ratios always compare against the faster solver per metric.
- **Tolerances & step policy**: ngspice runs at its defaults (`reltol=1e-3`, `vntol=1e-6 V`, `abstol=1e-12 A`). RustSpice uses fixed internal Newton (`reltol=1e-6`, `vntol=1e-10 V`, `abstol=1e-12 A`) and transient LTE (`reltol=1e-3`, `vntol=1e-6 V`, `abstol=1e-12 A`, `trtol=7`) tolerances with `BE -> BE -> BDF-2 -> Trapezoidal` breakpoint restarts and nominal `k × tstep` rawfile output (or internal steps via `--internal-points`).
- **Timing & memory accounting**: Interleaved rotating-order repetitions after one correctness warm-up. Peak RSS is polled from `/proc/<pid>/status` (`VmHWM`) on Linux and `proc_pid_rusage` (`RUSAGE_INFO_V4` `ri_lifetime_max_phys_footprint`) on macOS (identical metric for both children and RustSpice `--stats`). `noisy` flags series with `stddev / median > 0.2`.

```sh
cargo build --release -p rustspice-cli

# 1. Full 951-case accuracy & mutation suite
./target/release/rustspice bench-suite --no-timing --no-fuzz --scale small --teeth \
  --case-timeout 30 --max-rss-mib 2048 --report .work/suite-accuracy.md --json .work/suite-accuracy.json

# 2. Seeded random fuzzers (400 decks) and hostile mutants (200 decks)
./target/release/rustspice bench-suite --no-timing --scale small --fuzz-count 100 --seed 2 --filter fuzz_
./target/release/rustspice bench-suite --no-timing --scale small --fuzz-count 100 --seed 2 --filter mut_

# 3. 6-family head-to-head benchmark (b1–b6)
./target/release/rustspice bench-ngspice --reps 7 --output .work/bench-ngspice.md --json .work/bench-ngspice.json

# 4. 71-case performance suite & large 2D nonlinear MOS/SRAM arrays
./target/release/rustspice bench-suite --group performance --no-fuzz --scale small --reps 5 \
  --case-timeout 60 --max-rss-mib 4096 --report .work/suite-perf.md --json .work/suite-perf.json
./target/release/rustspice bench-suite --scale large --no-fuzz --filter fam_sram6t_tran_ --reps 5
./target/release/rustspice bench-suite --scale large --no-fuzz --filter fam_mos_array_tran_71 --reps 5

# 5. ETH Zurich Ozaki-II FP64 Metal GPU benchmark
./target/release/rustspice bench-ozaki --reps 5
```
