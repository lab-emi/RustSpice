# Architecture and Engineering Guide

## Compiler-driven heterogeneous architecture

RustSpice replaces legacy pointer-linked Array-of-Structures (AoS) SPICE architectures with a three-stage compiler-driven pipeline:

1. **Single Physics Equation Frontend (`#[spice_device]` & `rustspice-ir`)**:
   - Device equations are authored once as pure forward mathematical expressions for terminal current `I(V, θ)` and charge `Q(V, θ)`.
   - `rustspice-ir` lowers expressions into Static Single Assignment (SSA) graphs, synthesizes analytical Jacobians (`∂I/∂V`, `∂Q/∂V`) via forward-mode automatic differentiation and parameter pullbacks (`∂I/∂θ`) via reverse-mode automatic differentiation, and runs constant folding, algebraic simplification, common subexpression elimination (CSE), and dead code elimination (DCE).
2. **Pre-Compiled Conflict-Free Topology (`rustspice-core::soa` & `sparse`)**:
   - Devices are packed into 64-byte cache-line-aligned Structure-of-Arrays buffers (`DeviceSoaBuffer`).
   - Static linear conductances are pre-stamped once into `static_linear_csc_values`.
   - Dynamic and nonlinear terms are mapped via `CscGatherTable::active_nnz` and `active_rhs`, eliminating atomic contention and binary searches during Newton-Raphson and transient iterations.
   - All working vectors (`voltages`, `rhs`, `delta`, `prev_voltages`, `charge_history`) and sparse matrix buffers are pre-allocated during `Simulator::from_spice()`, guaranteeing zero heap allocations inside hot solve loops, and `.tran` rawfiles stream row-by-row in `O(1)` memory.
3. **Multi-Regime Solvers and Hardware Backends**:
   - **CPU (`rustspice-backend-cpu`, production)**: `pulp` runtime SIMD (`AVX-512` / `AVX2` / `NEON`), `rayon` work-stealing batch execution, and `Cranelift` native machine-code JIT compilation (`CraneliftTopologyJit`) for unrolled zero-indirection sparse LU factorization and forward/backward substitution on `x86_64` and `AArch64`.
   - **Multi-Regime Linear, Nonlinear & Frequency-Domain Solver (`rustspice-solver`, production)**: adapts automatically across **four sparse/dense tiers**:
     1. **`CraneliftTopologyJit` / `UnrolledSymbolicLu`**: zero-indirection machine-code LU for small/medium sparse matrices (`dim ≤ 500`, low fill).
     2. **`CircuitSparseLu` (`klu.rs`)**: KLU-class sparse direct solver with Kuhn/MC21 maximum transversal matching, iterative Tarjan BTF decomposition, per-block AMD fill-reducing ordering, left-looking Gilbert-Peierls sparse LU, zero-allocation pivot-reusing `refactor_block` with stability fallback, and transposed solves (`solve_transpose`) — handles medium and large 2D nonlinear circuits (diode/MOS/SRAM arrays up to 15k+ unknowns) **1.47×–2.82× faster end-to-end than `ngspice-47` KLU**.
     3. **`FaerSupernodal` (`FaerLuCache`)**: cached symbolic-once supernodal sparse LU retained for dense-front 3D grids (`max_block_dim ≥ 400 && avg_offdiag_deg ≥ 5.0`), sustaining **2.18×–3.24×** e2e speedups over KLU on 3D resistor meshes.
     4. **`DensePartialPivotLu` / `PCG`**: small dense fallbacks and iterative linear solves.
     Paired with constant-step factorization caching (`FactorCache` on the `hmax / 2^k` ladder), quadratic/secant trajectory prediction, contraction-rate Newton acceptance, Shamanskii Jacobian reuse, `pnjlim`/`fetlim` voltage damping, adaptive Gmin/source-stepping homotopy, divided-difference LTE adaptive `.tran` (`BE -> BE -> BDF-2 -> Trapezoidal`), `O(1)` streaming rawfiles, complex sparse LU `.ac` (`G ∪ C` + T/O line ABCD stamps), single-pass adjoint `.noise` ($Y(j\omega)^T \lambda = e_{\text{out}}$), and `1× LᵀUᵀ` DC adjoints.
   - **NVIDIA CUDA Batched DC (`rustspice-backend-cuda-simt::batch`, optional GPU)**: single-launch FP64 batched DC Newton-Raphson + sparse LU kernel (`kernels/batch_newton.rs` compiled via `rustc -Z codegen-backend=cuda_oxide` to `nvptx64-nvidia-cuda`, paired with a deterministic `solve_cpu_ref` rayon twin and runtime `libcuda` dynamic loading). The general `CudaSimtBackend` trait path and PCG helper currently run on CPU/rayon.
   - **Shader Codegen & CPU-Emulated Backends (prototype)**:
- **Apple Metal GPU Ozaki-II FP64 Emulation (`rustspice-backend-metal`, live Apple Silicon GPU)**: links native `Metal` and `MetalPerformanceShaders` frameworks on macOS (`metal_gpu.rs` + `ozaki.rs`) to execute ETH Zurich Ozaki-II (`arXiv:2609.37693v1`) FP64 DGEMM and Complex 3M ZGEMM directly on Apple Silicon GPUs via bit-exact `MPSMatrixMultiplication` (`FP16 -> FP32`, $\Lambda = 2^{24}$) and GPU-resident `U192 -> IEEE-754 f64` CRT compute shaders over zero-copy UMA shared memory (verified to `4.88e-16`–`1.51e-15` relative Frobenius error, reaching `298.6` effective FP64 GFLOP/s at $n = 4096$ on Apple M6); the device-eval `MetalUmaBackend` trait path also keeps `df64` CPU emulation and MSL codegen ([Ozaki-II GPU Study](ozaki_gpu_acceleration.md)).
     - **NVIDIA CUDA Tile (`rustspice-backend-cuda-tile`)**: probes `libcuda.so` and emits `cutile`-style kernel source while delegating execution to `CpuSimdBackend` + `rayon`.
     - **WebAssembly & WebGPU (`rustspice-backend-wasm`)**: emits WGSL `df64` shader strings and switches on CPU between `CpuSimdBackend` and software `Df64` evaluation.
   - **AI4EDA Bridge (`rustspice-py`, optional adapter)**: `PyO3` bindings (`PySimulator`, `DlPackTensor`) exporting `DLManagedTensor` capsules (`__dlpack__` / `__dlpack_device__`) for `PyTorch` and Apple `MLX`, kept outside the core Rust crates.

## Crate organization

| Crate | Maturity | Role |
| :--- | :--- | :--- |
| `rustspice-core` | Production | Strict SPICE netlist reader (`.if`/`.elseif`/`.else`/`.endif`, `.param`, `.func`, `.include`/`.lib`, `.subckt PARAMS`, `.temp`, `.osdi`/`.control pre_osdi`, `.ac`/`.noise`, waveforms & breakpoints), 64-byte aligned `DeviceSoaBuffer`, built-in physics for `R`/`C`/`L`/`K`/`V`/`I`/`E`/`F`/`G`/`H` (`POLY(1)`), extended diodes, MOSFET `LEVEL=1, 2, 3, 4 (BSIM1), 6 (Sakurai-Newton)` (`mos_models.rs`), BJT Gummel-Poon (`Q`), JFET (`J`), Statz MESFET (`Z`), behavioral `B` (forward-mode AD), switches `S`/`W`, lossless/lossy T-lines `T`/`O` (`devices_ext.rs`), `CscMatrix`/`CscGatherTable`, and live **OpenVAF OSDI v0.3/v0.4 C-ABI runtime** (`osdi.rs`) |
| `rustspice-ir` | Production | Symbolic SSA equation IR, forward/reverse automatic differentiation, CSE/DCE optimization, and multi-target shader/kernel codegen (`Rust`, `MSL`, `WGSL`, `CUDA Tile`, `CUDA PTX`) |
| `rustspice-macros` | Production | Procedural macro `#[spice_device]` for compile-time device Jacobian and adjoint code generation |
| `rustspice-backend-cpu` | Production | Branchless SIMD (`pulp`), multi-core batch runner (`rayon`), and `Cranelift` topology-specialized sparse LU machine-code JIT (`x86_64` / `AArch64`) |
| `rustspice-solver` | Production | Multi-regime sparse linear solver (`CraneliftJit`, KLU-class `CircuitSparseLu`, `FaerSupernodal`, dense LU, PCG), damped Newton-Raphson (`.op`, `.dc`), CPU/CUDA batched DC (`batch_dc`), adaptive LTE `.tran` with `O(1)` streaming, complex `.ac`, adjoint `.noise`, and discrete DC adjoint sensitivities |
| `rustspice-cli` | Production (Linux & macOS) | `rustspice` CLI (`run` with `--osdi`, `adjoint`, `codegen`, `bench-suite`, `bench-ngspice`, `bench-batch`, `bench-ozaki`) and automated `ngspice` differential accuracy/performance harness |
| `rustspice-backend-cuda-simt` | Hybrid (batch GPU production; SIMT trait CPU) | NVIDIA `cuda-oxide` FP64 batched DC Newton/LU kernel (`batch_newton.ptx`) + rayon `cpu_ref` twin; general `ComputeBackend`/PCG path delegates to CPU |
| `rustspice-backend-metal` | Hybrid (Ozaki-II Metal GPU live; device `df64` CPU) | Native Apple Silicon Metal + `MPS` FP16→FP32 + GPU `U192→FP64` CRT Ozaki-II FP64 DGEMM & Complex 3M ZGEMM (`ozaki.rs`, `metal_gpu.rs`), plus `df64` CPU emulation and MSL shader codegen |
| `rustspice-backend-cuda-tile` | Prototype (CPU delegate + CUDA codegen) | `libcuda` runtime probe and CUDA tile kernel emitter; execution delegates to `CpuSimdBackend` + `rayon` |
| `rustspice-backend-wasm` | Prototype (CPU delegate + WGSL codegen) | WGSL `df64` shader emitter; execution switches on CPU between `CpuSimdBackend` and software `Df64` |
| `rustspice-py` | Optional adapter | `PyO3` bindings and `DLPack` tensor bridge to `PyTorch` and Apple `MLX` |
