# RustSpice third-party notices

Project code is covered by the [Apache License 2.0](LICENSES/Apache-2.0.txt).
Retain [NOTICE](NOTICE) and all applicable upstream notices with copies.
Dependencies and external inputs keep their own terms.

## Circuit decks and generated GPU code

[The input register](third-party/inputs.csv) identifies 878 SPICE cases,
their support files, proposed patches and the CUDA kernel. Differential
test records document the test oracle. They do not establish authorship.
The decks have no individual SPDX headers. The
[patch archive](benchmarks/proposed-fixes/README.md) records work on RustSpice.
Exclude standalone deck and patch distributions until their origins,
includes and any external model licenses are confirmed.

[The kernel recipe](crates/rustspice-backend-cuda-simt/kernels/README.md)
uses [cuda-rust](https://github.com/NVIDIA/cuda-rust/tree/a4a939a9b5f01f3bf712e92386922e1bc7c434a9).
The existing PTX digest identifies the checked-in output. A matching rebuild
and review of any incorporated libdevice material against the applicable
[CUDA terms](https://docs.nvidia.com/cuda/eula/index.html) remain open.
Withhold PTX-bearing releases until both checks are complete.

ngspice supplies external comparisons. Obtain OpenVAF, OSDI modules and
compact models under their own terms from the corresponding providers.
