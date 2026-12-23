# RustSpice third-party notices

Project code is covered by the [Apache License 2.0](LICENSES/Apache-2.0.txt).
Retain [NOTICE](NOTICE) and all applicable upstream notices with copies.
Dependencies and external inputs keep their own terms.

## Circuit decks and historical patches

The [input register](third-party/inputs.csv) pins the test decks, their
support files, archived patches, two library test harnesses, a separate
CMOS example and GPU build inputs. Run
`python3 -B benchmarks/checks/check_sources.py` from this repository
to verify the hashes, case identities, library references and patch
targets. Add `--csv` to print a candidate register for review.

[The initial suite](https://github.com/lab-emi/RustSpice/commit/68b76cd260bd10fbd2eaf33a97924dc2cee14616)
introduced all 878 case paths, seven libraries and three metadata files.
The [suite specification](benchmarks/SUITE_SPEC.md) records how the
authors developed and calibrated the cases. The
[reviewed case tree](https://github.com/lab-emi/RustSpice/tree/5958829ab3272c4c7b7229b1ef3ac4a2998d763f/benchmarks/cases)
includes subsequent changes. Five decks use local libraries, including
an abbreviated `.inc`, a nested include and a section selector. Three
intentionally request absent libraries and one includes a cycle.
Preserve those failure cases. The checker reads the recorded subset of
directives without running a simulator or following arbitrary paths.

The [project's patch notes](benchmarks/proposed-fixes/README.md)
document the authorship and purpose of the ten archived proposals.
Their 17 distinct targets are RustSpice code and tests. The project
license covers those changes, the notes, the two Rust harnesses and
the three harness metadata files. The archive includes experimental
variants. Only four patches pass `git apply --check --cached` individually
against an index loaded from `7bb6d365cff858e96612584d1af5e51ef932df84`,
the parent of the initial suite. Use the archive as a historical record.

The simulation oracle supplies comparison results only. The decks and
libraries have no individual license headers. Keep them and the separate
[CMOS example](examples/cmos_ring_oscillator.sp) out of distribution
bundles pending confirmation of origin and model permissions.

## Generated GPU code

[The kernel recipe](crates/rustspice-backend-cuda-simt/kernels/README.md)
uses [cuda-rust](https://github.com/NVIDIA/cuda-rust/tree/a4a939a9b5f01f3bf712e92386922e1bc7c434a9).
The existing PTX digest identifies the checked-in output. A matching rebuild
and review of any incorporated libdevice material against the applicable
[CUDA terms](https://docs.nvidia.com/cuda/eula/index.html) remain open.
Withhold PTX-bearing releases until both checks are complete.

ngspice supplies external comparisons. Obtain OpenVAF, OSDI modules and
compact models under their own terms from the corresponding providers.
