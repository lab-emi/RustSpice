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

## What it does

RustSpice simulates electrical circuits described by SPICE netlists. Start with a
bias point, inspect a frequency response or follow a voltage through a transient.
The result depends on the component models, stimulus, solution method and
tolerances. Keep that information with each waveform so another engineer can
reproduce the run.

## Try it

From this repository, use the pinned Rust toolchain. This command builds the CLI and
shows the available inputs without installing a PDK.

```console
$ cargo run --locked --release --bin rustspice -- run --help
```

Look for the analysis and output options. For a first circuit, choose a voltage
divider with a known DC solution. Compare the node voltage with the resistor ratio
before introducing nonlinear models. Set a reference node and verify the units of
every component value.

## Use it with other tools

Export a netlist from RustSchem or provide one directly. Resolve included files and
model names before starting a sweep. Inspect raw results in a compatible viewer. For
a comparison with ngspice, use the same models, operating temperature and stimulus,
then align samples by time or frequency before computing an error.

## How it is checked

Analytical cases test simple circuits. Separate comparisons exercise compact models,
convergence behavior and waveform accuracy against external results. Check the
residual and diagnostic status before scoring a point. Preserve failed samples in a
sweep and explain how interpolation affects the reported difference.

See the [Architecture](docs/architecture.md) for details.

## Results

<!-- facts:RustSpice -->
The historical compact-model comparison reports a nonzero deviation from ngspice. Compare against the declared numerical tolerance. Repeatability within one backend and agreement between simulators are separate tests.
<!-- /facts:RustSpice -->

## Limits

Device support and analysis options vary by model and backend. A converged operating
point alone cannot establish transient accuracy or stability. Treat results from
missing models or unsupported statements as incomplete. Check redistribution rights
before including external decks or generated device kernels in a package.

## Acknowledgements

ngspice provides an external circuit reference. Credit goes to the OpenVAF and OSDI projects and to the authors of the compact models.

## Contribute and license

Attach a minimal redistributable netlist, requested analysis and tolerances. Report
the first failing bias point or sample. Sign off contributions with `git commit -s`.
See the [Apache license](LICENSE), [project notice](NOTICE) and [third-party
notices](THIRD_PARTY_NOTICES.md).
