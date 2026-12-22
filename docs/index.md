---
title: RustSpice
description: "Solve circuit operating points, transients and AC responses."
---

# RustSpice

Solve circuit operating points, transients and AC responses. Report the numerical tolerance, solver, models and stimulus for each comparison.

## Scope

<!-- facts:RustSpice -->
The historical compact-model comparison reports a nonzero deviation from ngspice. Compare against the declared numerical tolerance. Repeatability within one backend and agreement between simulators are separate tests.
<!-- /facts:RustSpice -->

## Read the guides

- [Architecture](architecture.md)
- [Compact-model checks](foundry-qualification.md)
- [Large-signal RF](large-signal-rf.md)

## Acknowledgments

ngspice provides an external circuit reference. Credit goes to the OpenVAF and OSDI projects and to the authors of the compact models.
