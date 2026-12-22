# Compact-model comparison

The historical compact-model comparison with ngspice included a 0.089% deviation. Compare against the declared numerical tolerance. Repeatability within one backend and agreement between simulators are separate tests.

The G18 integration test runs the same transistor-level decks through RustSpice and the KLU build of ngspice-47. It covers the typical corners of IHP SG13G2 at 1.2 V, SKY130A at 1.8 V, and GF180MCU D at 3.3 V. Each set includes a DC I–V and inverter transfer sweep, a loaded inverter, a 21-stage inverter chain, 5- and 11-stage ring oscillators, and 6T SRAM read, write, and hold cycles. The 64-bit SRAM fixture includes transistor precharge and write drivers.

Both simulators load the same OpenVAF-compiled IHP PSP103 libraries using `pre_osdi`. The DC deck exercises the quasi-static and NQS model variants. A second loaded inverter uses NQS devices and `.options method=gear` for the transient. For SKY130A and GF180MCU D, ngspice runs its native BSIM4 implementation and RustSpice runs Verilog-A BSIM4 over OSDI. The test uses the installed PDK model cards, including their subcircuit geometry, nested includes, corner expressions, and width and length bins. The installed GF180MCU D 3.3 V cards specify BSIM4. [GF180MCU model documentation](https://gf180mcu-pdk.readthedocs.io/en/latest/analog/model_parameters/LV/LV_1_4_1.html)

## Run

Set the PDK roots to the directories containing `libs.tech`. Set `RUSTSPICE_BSIM4_VA` to `code/bsim4/vacode/bsim4.va` from the VA-Models checkout, with its companion Verilog-A headers alongside it. The qualification uses the snapshot at `bae7b09f6c423cad8564a220151d894619e30d1b`. Keep that model source in a separate checkout under its upstream license. [VA-Models BSIM4 source](https://github.com/dwarning/VA-Models/tree/bae7b09f6c423cad8564a220151d894619e30d1b/code/bsim4/vacode)

```sh
export RUSTSPICE_NGSPICE=/absolute/path/to/ngspice
export RUSTSPICE_OPENVAF=/absolute/path/to/openvaf-r
export RUSTSPICE_IHP_PDK=/absolute/path/to/ihp-sg13g2
export RUSTSPICE_SKY130_PDK=/absolute/path/to/sky130A
export RUSTSPICE_GF180_PDK=/absolute/path/to/gf180mcuD
export RUSTSPICE_BSIM4_VA=/absolute/path/to/VA-Models/code/bsim4/vacode/bsim4.va

cargo test --release -p rustspice-cli --test foundry_osdi_qualification \
  live_foundry_osdi_qualification -- --ignored --nocapture
```

OpenVAF builds each library once per test run. The test prepares a working copy of the BSIM4 source that accepts signed fit coefficients before binning. The RustSpice SPICE reader supplies the circuit nominal temperature and native BSIM4 C–V selector defaults and preserves explicit card values.

Use `rustspice run <deck> --osdi <library>` to load a library outside the test. The flag is repeatable. A loaded `bsim4va` module supplies the equations for native level 14 and 54 MOS cards. A loaded `bsim3_va` module supplies the equations for native level 8 and 49 cards. `--osdi-time-invariant` enables transient linearization reuse for smooth libraries whose equations have no explicit time dependence. The qualification enables it for the tested compact models.

## Measurements

The test writes decks, rawfiles, simulator logs, and a `rusteda.v1` JSON report under `.work/foundry-qualification/<pid>/`. The report records both simulators' measurements and their relative errors. Inverter delay uses 50% rail crossings and slew uses the 20% and 80% crossings. Ring delay is the last full period divided by twice the number of stages. SRAM read delay uses a 20% bitline drop and SRAM write delay uses the storage node's 50% crossing. Switching energy is the integrated power drawn from the VDD source over the specified cycle.

The test checks the accuracy limit of 0.5%, compares RustSpice waveform samples bit for bit across repeat runs, and measures the 64-bit SRAM case with three runs per simulator. It sets `RAYON_NUM_THREADS=1` and `OMP_NUM_THREADS=1` and reports both the median analysis time and the median subprocess wall time for each PDK. The 1.5× gate uses the IHP SRAM benchmark, where both simulators execute the same PSP103 implementation. Analysis time excludes model compilation and process startup.
