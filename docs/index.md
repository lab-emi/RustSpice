---
title: RustSpice
description: "Solve circuit operating points, transients and AC responses."
---

# RustSpice

Solve circuit operating points, transients and AC responses. Report the numerical tolerance, solver, models and stimulus for each comparison.

## Scope

The historical compact-model comparison with ngspice included a 0.089% deviation. Compare against the declared numerical tolerance. Repeatability within one backend and agreement between simulators are separate tests.

## Read the guides

- [Architecture](architecture.md)
- [Compact-model checks](foundry-qualification.md)
- [Large-signal RF](large-signal-rf.md)

## Acknowledgments

ngspice provides an external circuit reference. Credit goes to the OpenVAF and OSDI projects and to the authors of the compact models.
