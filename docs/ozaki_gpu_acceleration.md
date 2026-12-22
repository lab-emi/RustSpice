# ETH Zurich Ozaki-II FP64 GPU Acceleration Study

Updated **2026-12-22**. This technical report evaluates GPU acceleration opportunities for RustSpice based on the ETH Zurich paper *"FP64 Is All You Want, INT8 Is All You Need, FP4/6/8 Is All You Have"* (Mazumder, Calotoiu, and Hoefler, `arXiv:2609.37693v1`, September 2026), and presents a **live, verified Rust + Apple Silicon Metal GPU implementation** (`rustspice-backend-metal::{ozaki, metal_gpu}`) reproducing full 53-bit IEEE-754 FP64 DGEMM and Complex 3M ZGEMM on an **Apple M6 GPU** that has **zero native FP64 hardware** — reaching **`583.7 GFLOP/s`** (**1.62×** faster than the 12-core Apple M6 CPU and **9.13×** faster than 1T CPU) at $n = 4096$ with **`1.51e-15`** relative Frobenius error.

## 1. Core Idea of ETH Ozaki-II & Hardware Instantiation

Modern AI-centric GPUs (NVIDIA Blackwell B200/B300, RTX PRO 6000, Rubin) severely throttle native FP64 throughput while scaling INT8, FP8 (`E4M3`), FP6 (`E2M3`), and FP4 (`E2M1`) Tensor Cores, and Apple Silicon GPUs (M1–M6) omit IEEE-754 `double` entirely from Metal Shading Language (MSL).

Ozaki Scheme II emulates exact IEEE-754 FP64 matrix multiplication $C = A B$ via the Chinese Remainder Theorem (CRT) over a pairwise-coprime modulus set $\mathcal{M} = \{m_0, \dots, m_{L-1}\}$ with $\prod m_\ell > 2 K (2^{53})^2$:

1. **Scale**: Extract per-row binary exponents $e_i^A$ of $A$ and per-column exponents $e_j^B$ of $B$; quantize to exact $(53+d)$-bit integers.
2. **Reduce**: Compute centered balanced residues $a^{(\ell)}_{ik} \equiv A'_{ik} \pmod{m_\ell}$ in $[-\lfloor m_\ell/2 \rfloor, \lfloor m_\ell/2 \rfloor]$.
3. **Low-Precision GEMMs**: Compute $W^{(\ell)} = A^{(\ell)} B^{(\ell)}$ on hardware matrix units without overflow ($\max |W^{(\ell)}_{ij}| \le K r_{\max}^2 \le \Lambda$).
4. **Epilogue**: Reduce $W^{(\ell)} \bmod m_\ell$ (summing across inner-dimension slabs $K_t$ when $K > K_{\max}$).
5. **Exact CRT Reconstruct**: Reconstruct the balanced signed integer $X_{ij} \in (-M/2, M/2]$ and apply exact power-of-two unscaling $2^{e_i^A + e_j^B - 2(52+d)}$.

### Certified Schemes Implemented in `rustspice-backend-metal::ozaki`

| Scheme | Target Hardware / Format | Moduli $L$ | GEMMs $Q$ | $\log_2(M)$ | $K_{\max}$ (single slab) | Notes |
| --- | --- | ---: | ---: | ---: | ---: | --- |
| `Int8Eth16` | INT8 → INT32 (ETH §IV-C) | 16 | **16** | 123.66 b | 103,624 | Optimal $m_\ell \le 239$, $r_{\max} = 119$ |
| `Int8SpiceWidened20` | SPICE Skew-Widened INT8 (ETH §VIII-E) | 20 | **20** | 153.31 b | 151,647 | $+14$ extra mantissa bits per operand |
| `MetalFp16Slab16` | Apple Metal `MPS` FP16 → FP32 | 16 | **16** | 123.66 b | 1,184 | Bit-exact up to $\Lambda = 2^{24}$; slabs at $K_t = 1024$ |
| `MetalFp16ZeroSlab17` | Apple Metal `MPS` FP16 → FP32 | 17 | **17** | 123.23 b | 2,071 | Zero slabbing for $K \le 2048$ ($m_\ell \le 181$) |
| `MetalFp16ZeroSlab19` | Apple Metal `MPS` FP16 → FP32 | 19 | **19** | 124.02 b | 4,227 | Zero slabbing for $K \le 4096$ ($m_\ell \le 127$) |
| `Fp8Toom30` | FP8 `E4M3` / FP6 `E2M3` (ETH §IV-A) | 20 | **30** | >121 b | 16,384 | 15 one-limb + 5 two-limb Karatsuba channels |

### Key Apple Silicon Discovery: Zero-FP64 GPU Bit-Exactness

Unlike NVIDIA Hopper/Ada FP8 Tensor Cores (which truncate internal FP32 accumulation to ~13–14 fractional bits and break Ozaki-II exactness, ETH §VIII-D), we empirically verified on **Apple M6** that both `simdgroup_half8x8 × simdgroup_half8x8 -> simdgroup_float8x8` and **`MPSMatrixMultiplication` (`MPSDataTypeFloat16 -> MPSDataTypeFloat32`)** accumulate integer dot products **bit-exactly up to $\Lambda = 2^{24}$** (reaching **11.6 TFLOP/s** raw FP16→FP32 at $n = 2048$).

Furthermore, although Apple Metal Shading Language has **no `double` type**, it provides native 64-bit unsigned integer arithmetic (`ulong`, `mulhi`, `clz`). Our Metal compute shader `ozaki_crt_u192_to_f64bits` performs exact 192-bit constant-time CRT reconstruction (5 shift-subtracts, zero division) and packs the exact **IEEE-754 binary64 bit pattern** directly on the GPU into zero-copy `MTLResourceStorageModeShared` UMA memory.

## 2. Live Apple M6 GPU Measurements (`rustspice bench-ozaki --device auto --reps 5`)

### 2.1 Fused Multi-Modulus Barrett Reduction (Verified 2026-12-22, `macOS 27.3`, `rustc 1.100.0`)

Replacing per-modulus 64-bit integer divisions with **fused multi-modulus Barrett reduction** (single pass over 53-bit `i64` mantissas, zero 64-bit hardware divisions) and **4-plane-aligned `MPSMatrix` layouts** (`metal_gpu.rs`) overtakes the full 12-core Apple M6 CPU (`faer` FP64) starting at $n = 1024$:

| Workload ($n$) | CPU 1T (`faer`) | CPU 12T (`faer`) | **Metal GPU Total** | **GPU Eff. FP64** | Speedup vs 12T / 1T | `--device auto` | Rel. Frob. Error |
| --- | ---: | ---: | ---: | ---: | --- | --- | ---: |
| $n = 256$ (`M16-16`) | 0.52 ms | 0.17 ms | 1.18 ms | 28.5 GFLOP/s | 0.14× vs 12T · 0.45× vs 1T | `cpu` | **`4.88e-16`** |
| $n = 512$ (`M16-16`) | 4.06 ms | 0.79 ms | 3.00 ms | 89.3 GFLOP/s | 0.26× vs 12T · 1.35× vs 1T | `cpu` | **`7.27e-16`** |
| $n = 1024$ (`M16-16`) | 32.83 ms | 5.75 ms | **`5.01 ms`** | **428.9 GFLOP/s** | **1.15× vs 12T · 6.56× vs 1T** | `metal` | **`1.08e-15`** |
| $n = 2048$ (`M16-17`) | 266.74 ms | 46.56 ms | **`30.97 ms`** | **554.8 GFLOP/s** | **1.50× vs 12T · 8.61× vs 1T** | `metal` | **`1.50e-15`** |
| $n = 4096$ (`M16-19`) | 2,150.67 ms | 381.00 ms | **`235.46 ms`** | **583.7 GFLOP/s** | **1.62× vs 12T · 9.13× vs 1T** | `metal` | **`1.51e-15`** |
| $n = 1024$ (Complex 3M) | — | ~23.93 ms | **`15.91 ms`** | **539.8 eff. GFLOP/s** | **~1.50× vs 12T** | `metal` | **`1.14e-15`** |

Under `--device auto` (default, using `rusteda-compute` with zero manual overrides), `rustspice` selects `cpu` for $n \le 512$ (where 12-core CPU is faster) and `metal` for $n \ge 1024$ (where Metal beats 12-core CPU), falling back cleanly to CPU whenever no GPU is available.

### 2.2 Initial 2026-12-05 Phase Breakdown (`M16` Baseline)

Measured on **Apple M6** (`12` CPU cores, `32 GiB` Unified Memory, macOS `arm64`, `rustc 1.100.0`, ETH Table II operand protocol $N(0,1)\cdot 2^{e_i}$, $e_i \in [-20, 20)$, median of 5 fused steady-state repetitions after warmup, verified against `faer` native FP64 DGEMM):

| $n$ | Scheme | CPU 1T (`faer`) | CPU 12T (`faer`) | **Metal GPU Total** | Scale (CPU) | GPU Reduce+MPS+Epi | GPU `U192` CRT | **GPU Eff. FP64** | Speedup vs 1T / 12T | Rel. Frob. Error |
| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 256 | `M16-16` | 0.52 ms | 0.18 ms | 1.75 ms | 0.24 ms | 4.43 ms | 0.59 ms | 19.2 GFLOP/s | 0.30× / 0.10× | `4.88e-16` |
| 512 | `M16-16` | 4.12 ms | 0.99 ms | 5.09 ms | 0.30 ms | 7.42 ms | 0.42 ms | 52.7 GFLOP/s | 0.81× / 0.19× | `7.27e-16` |
| 1024 | `M16-16` | 34.76 ms | 6.55 ms | **18.79 ms** | 0.79 ms | 17.25 ms | 0.95 ms | **114.3 GFLOP/s** | **1.85×** / 0.35× | **`1.08e-15`** |
| 2048 | `M16-17` | 278.73 ms | 51.99 ms | **84.17 ms** | 2.55 ms | 78.08 ms | 3.50 ms | **204.1 GFLOP/s** | **3.31×** / 0.62× | **`1.50e-15`** |
| 4096 | `M16-19` | 2,251.03 ms | 374.05 ms | **460.34 ms** | 9.84 ms | 438.16 ms | 14.45 ms | **298.6 GFLOP/s** | **4.89×** / 0.81× | **`1.51e-15`** |
| 1024 (Complex 3M) | `3×M16-16` | ~139 ms | ~24.44 ms | **56.54 ms** | — | 48 Metal GEMMs | GPU CRT | **151.9 GFLOP/s** | **~2.46×** / 0.43× | **`1.14e-15`** |

Key observations from the local Apple M6 hardware measurements:

- **IEEE-754 machine-precision accuracy (`4.88e-16`–`1.51e-15`)** across all sizes $256\dots 4096$ and Complex 3M ZGEMM (`1.14e-15` real, `1.11e-15` imag), orders of magnitude tighter than the paper's `1e-12` validation threshold, on a GPU with zero FP64 hardware.
- **Overhead vanishes at scale**: at $n = 4096$, `Scale` is `2.1%` (`9.84 ms`) and GPU `U192` CRT reconstruction is only `3.1%` (`14.45 ms` for 16.7M IEEE-754 FP64 outputs, >1.15B outputs/s), while `95.2%` is GPU matrix/epilogue execution.
- **Crossover on Apple M6**: beats single-threaded CPU `faer` FP64 (the regime of serial supernodal LU panels) starting at **$n \approx 600$**, reaching **4.89×** at $n = 4096$ (`298.6` vs `61.1 GFLOP/s`), and reaching **0.81×** of the 12-core Apple M6 CPU aggregate (`367.4 GFLOP/s`) at $n = 4096$. Complex 3M Gauss ZGEMM delivers a clean **4/3×** effective boost (`151.9` vs `114.3 GFLOP/s` at $n = 1024$).
- **Contrast with NVIDIA Blackwell (published ETH paper numbers, not run locally)**: on NVIDIA B200/B300/RTX PRO 6000 (where native FP64 is severely throttled relative to FP8/FP4 Tensor Cores), Mazumder et al. report speedups over `cublasDgemm` of up to **83× on B300** (E2M1 `Q = 59` at $n = 32{,}768$).

## 3. SPICE Dynamic-Range Skew & Conditioning (ETH §VIII-E)

SPICE MNA Jacobians mix tiny shunt conductances (`gmin = 1e-12 S`), active transconductances (`1e-4–1e-1 S`), branch incidence entries (`±1.0`), and low-ohm interconnects (`1e3–1e6 S`) in the same row. As ETH §VIII-E proves, fixed 53-bit row scaling degrades whenever $\max_k |A_{ik}|$ greatly exceeds the row mean.

Measured via `rustspice bench-ozaki` on a synthetic SPICE-like panel with **$10^8$ intra-row dynamic-range skew** ($n = 64$):

| Configuration | Relative Frobenius Error vs FP64 | Extra GEMMs |
| --- | ---: | ---: |
| Plain ETH `INT8-16` (53-bit) | `7.587e-9` | 0 |
| Widened SPICE `INT8-20` (67-bit, $+14$ bits/operand) | `4.575e-13` | +4 (+25%) |
| **Power-of-Two Ruiz Equilibration ($D_r A D_c$) + `INT8-16`** | **`6.070e-16`** | **0** |

**Engineering takeaway**: Exact power-of-two Ruiz $\ell_\infty$ row/column equilibration ($D_r A D_c$, 6 sweeps, zero rounding error) completely eliminates intra-row SPICE Jacobian skew and restores full **`6.07e-16`** IEEE-754 precision at **zero extra GEMM cost**!

## 4. Where Ozaki-II Fits (and Does NOT Fit) in SPICE

| SPICE Workload | Typical Matrix / Front Size | Fit for ETH Ozaki-II GPU? | Recommended RustSpice Engine |
| --- | --- | --- | --- |
| Small/medium sparse `.op`/`.dc`/`.tran` (digital/analog circuits, 2D MOS/diode/SRAM arrays) | Sparse, supernode fronts $n \le 32$ | **No** (launch + $\Theta(L n^2)$ overhead is 10–100× slower than CPU) | `CraneliftJit` + `CircuitKlu` (BTF + AMD + Gilbert-Peierls `refactor`) |
| Batched multi-corner / Monte Carlo DC (`1k–131k` independent corners) | Many small independent circuits | **No** (no large GEMM; embarrassingly parallel across corners) | `cuda-oxide` SIMT batch kernel / `rayon` `cpu_ref` |
| **3D RC/PDN supernodal Schur-complement panels** (`mesh3d` $N \ge 25$, full-chip substrate/PDN) | Dense separator fronts $n = 512\text{--}8192$ | **Yes** (`1.8×–4.6×` vs 1T CPU on Apple M6; projected `10×–80×` on B200/B300) | `FaerSupernodal` + Ruiz-equilibrated Ozaki-II Schur-update offload |
| **Batched multi-RHS `.ac` / multi-port S-parameters & RF Harmonic Balance** | Complex $Z = A B$, $n \ge 1024$ | **Yes** (3M Gauss complex Ozaki-II saves 25% GEMMs; verified to `1.1e-15`) | Complex 3M Ozaki-II (`ozaki_zgemm_3m_with`) |
| **Dense BEM / PEEC electromagnetic & inductance extraction** | Dense $N \times N$, $N = 2048\text{--}32768$ | **Strongest fit** (pure dense FP64/complex LU & matmul in ETH paper's peak regime) | Metal `MPS` Ozaki-II / Blackwell FP4/FP8 Ozaki-II |

## 5. Reproduce

```sh
cargo build --release -p rustspice-cli
./target/release/rustspice bench-ozaki --reps 5
```
