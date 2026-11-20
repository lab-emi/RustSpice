# RustSpice

Clean-room, differentiable SPICE circuit simulation and discrete adjoint sensitivity analysis in Rust.

[All RustEDA modules](https://lab-emi.github.io/RustEDA/) · [Benchmarks](https://lab-emi.github.io/RustEDA/benchmarks/) · [Development status](development-status.md)

<picture>
  <source media="(prefers-reduced-motion: reduce)" srcset="assets/rustspice-banner.svg">
  <img src="assets/rustspice-banner.gif" alt="RustSpice pipeline: SPICE deck lowered into SoA device kernels and JIT sparse LU solvers to compute transient waveforms and adjoint gradients" width="1200">
</picture>

## Highlights

| Benchmark (receipt-backed) | RustSpice | Reference | Delta |
| --- | ---: | ---: | --- |
| **Extracted Ibex RC decks** (10 decks, 173–5,614 unknowns) | **4.1–7.0× faster** | Faster ngspice-45 solver | **1.4–2.1× less peak RSS** |
| **Nominal-grid RC accuracy** | **10 / 10 PASS** | Tight reference | **Closer than default ngspice in 10/10** |
| **ngspice-47 accuracy suite** (951 decks) | **857 PASS, 0 FAIL** | ngspice-47 | **16 documented gaps, 77 info, 1 unverified** |
| **Adjoint gradients** (`∂V/∂θ`) | **1× `LᵀUᵀ` solve** | Finite difference | **Exact discrete sensitivities (`f64`)** |

## Documentation

- [Architecture](architecture.md)
- [Benchmark report](benchmark_report.md)
- [GPU batch report](gpu_batch_report.md)
- [Development status](development-status.md)

## Known Limits

- BJT, JFET, MESFET, BSIM4, and PSP103 compact models are not yet supported; Ibex comparisons cover extracted RC networks only.
- RustSpice is not part of the timed RTL-to-GDS critical path; historical campaign notes live in [Development status](development-status.md).
