<!-- SPDX-License-Identifier: Apache-2.0 -->
<p align="center">
  <img src="docs/assets/rustspice-wordmark.svg" alt="RustSpice" width="360">
</p>

# RustSpice

Circuit simulation, implemented in Rust. Solve circuit operating points, transients and AC responses.

[Documentation](docs/index.md) · [RustEDA](https://github.com/lab-emi/RustEDA) · [License](LICENSE)

<picture>
  <source media="(prefers-reduced-motion: reduce)" srcset="docs/assets/rustspice-banner.svg">
  <img src="docs/assets/rustspice-banner.gif" alt="RustSpice workflow for circuit simulation" width="1200">
</picture>

## Scope

<!-- facts:RustSpice -->
The historical compact-model comparison reports a nonzero deviation from ngspice. Compare against the declared numerical tolerance. Repeatability within one backend and agreement between simulators are separate tests.
<!-- /facts:RustSpice -->

Report the numerical tolerance, solver, models and stimulus for each comparison.

## Quick start

Build the command-line tool from a recursive checkout and inspect its
supported options before selecting a backend or process.

```sh
cargo build --locked --release --bin rustspice
target/release/rustspice --help
```

## Documentation

- [Architecture](docs/architecture.md)
- [Compact-model checks](docs/foundry-qualification.md)
- [Large-signal RF](docs/large-signal-rf.md)

## Acknowledgments

ngspice provides an external circuit reference. Credit goes to the OpenVAF and OSDI projects and to the authors of the compact models.

## License

See the [Apache license](LICENSE), [project notice](NOTICE) and
[third-party notices](THIRD_PARTY_NOTICES.md).
