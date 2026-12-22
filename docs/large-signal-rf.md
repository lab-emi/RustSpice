<!-- SPDX-License-Identifier: Apache-2.0 -->
# Large-signal RF simulation

Run a single-tone harmonic balance calculation with the following deck.

```spice
Biased diode stage
.param PIN_DBM=9
P1 src 0 portnum=1 z0=50 type=sine freq=100meg dbm={PIN_DBM} phase=0
Vbias bias 0 1
Rb bias mid 120
C1 src mid 200p
D1 mid out d
.model d d(is=1e-12 n=1.1 cjo=1p tt=1p)
C2 out 0 5p
P2 out 0 portnum=2 z0=50
.hb fund=100meg nharm=23
.meas hb vfund find v(out) at=100meg
.four 100meg v(out) i(P2)
.end
```

```sh
rustspice run diode.sp --hb-json hb.json --raw steady.raw --stats stats.json --threads 4
```

## Port and frequency conventions

A driven `P` port is a Thevenin generator. `dc` is the open-circuit bias in volts. A sine of available power `dbm` has open-circuit peak amplitude
`sqrt(8 Re(z0) 10^(dbm/10) 1e-3)` volts. `phase` gives the sine phase in degrees. The default type is `dc`. An unexcited port terminates the RF network. The original small-signal port conventions apply to decks without any large-signal directives.

HB uses the specified complex impedance at each frequency. Use `z_h2=0.1+0j`, `gamma_h2=(-1,0)` for a short on a real reference, or `gamma_h3=(1,0)` for an open. Alternatively, `z_file="load.s1p"` uses the Touchstone admittance interpolator from AC at the actual harmonic frequency. Per-order values take precedence over the file. With two tones, `K` in `z_hK` and `gamma_hK` is the harmonic zone `|i + j|` of the product `i f1 + j f2`. The in-band intermodulation products `2 f1 - f2` and `2 f2 - f1` are therefore in zone 1 with both carriers, `3 f1` and `2 f1 + f2` are in zone 3, and `f2 - f1` is in the baseband zone 0, which keeps `z0` or the `z_file` value. DC uses the real bias resistance. In transient and shooting, a reactive reference is realized by a series inductor or capacitor matched at the first RF tone. Frequency-specific terminations apply only to HB. In AC the first tone is the reference phasor, with the second tone used at its own frequency. SP continues to excite each port independently.

For a two-tone drive, change the input and analysis cards together.

```spice
P1 src 0 portnum=1 z0=50 type=twotone freq=28G dbm=-17 phase=0 freq2=28.01G dbm2=-17 phase2=0
.hb fund=(28G,28.01G) nharm=(3,3) maxorder=5 oversample=2
```

The two FFT axes are the phases of the two sources. Each uses the next power of two at or above `oversample * (2*K+1)`. The oversampling default is 2. `maxorder` trims the rectangular basis. Request enough order to capture nonlinear mixing and check convergence by increasing both limits. Degenerate frequency bins are refused. For harmonically related drives use a single fundamental. Two-tone HB has no single-period raw plot or `.four` analysis.

HB starts at the bias point or a supplied solution. It uses damped Newton iterations with adaptive source continuation on failure. The direct path assembles the real conversion matrix and solves with sparse LU. Above 2,000 real unknowns, restarted GMRES applies the Jacobian with FFTs and uses a mean-derivative block preconditioner. Pass `--hb-gmres-threshold 0` to force GMRES. The solver API is `Simulator::run_hb(&spec, initial_guess, threshold)`. Pass the same basis and topology when reusing `Spectrum::solution`. Linear multiports use the AC frequency-domain stamps, including Touchstone Y blocks and T and O lines. OSDI uses the installed model's current, charge and Jacobian callbacks. Native incremental Meyer capacitances are integrated along the straight path from zero bias.

## Shooting

Add `.pss fund=100meg tstab=20n maxiter=15 reltol=1e-8 method=shooting` to the diode example. Run with `--pss-json pss.json`. Both analyses may appear together. The shooting solver advances the optional stabilization interval, restores a transient checkpoint for each sensitivity column and closes the period with a damped Newton update. It captures 512 uniform subintervals plus the endpoint. Internal transient steps can be smaller. The returned FFT retains DC and 63 positive harmonics. Use commensurate sources. The shooting state uses the circuit unknowns and device charge histories. Distributed-delay history comes from the stabilized checkpoint, so verify long delay lines with a longer stabilization run.

For a time-domain reference, replace each Y block by a passive causal SPICE realization. The transient solver's explicit `--allow-dc-only-snp` approximation removes frequency dependence and is unsuitable for an RF comparison. For stiff PSP103 NQS transients use `.options method=gear` and check step convergence.

## Output and measurement conventions

| Option | Format | Contents |
| --- | --- | --- |
| `--hb-json PATH` | `rustspice.hb.v1` | Frequencies, solver status, phasors, port waves, summary and SOA |
| `--pss-json PATH` | `rustspice.pss.v1` | Same fields with solver mode `shooting` |
| `--sweep-json PATH` | `rusteda.rf-sweep.v1` | Axes, points, convergence, violations and pull optima |
| `--raw PATH` | SPICE binary raw | Single-tone HB and PSS each append one transient plot |
| `--stats PATH` | Run statistics JSON | Analysis timings, measurements, Fourier series and operating-limit violations |

`harmonics` contains `index`, signed `orders` and `freq_hz`, sorted by nonnegative frequency with DC first. Look up a specific tone by its orders. A beat product can precede both input tones. Each entry in `node_phasors` and `branch_phasors` is indexed by harmonic. Pairs are `[real, imaginary]` in peak volts and amperes with a cosine time reference. Reconstruct the waveform as DC plus the real parts of the positive-frequency phasors multiplied by `exp(j 2π f t)`. Branch current enters the positive source terminal.

Port `a` and `b` are incident and reflected RMS power waves in √W, directed into and out of the DUT. `pav_w`, `pin_w` and `pout_w` sum the fundamental tones. Per-bin `harmonics_dbm` uses the absolute net power. `summary.pin_dbm` is available input power and `pin_delivered_dbm` is net delivered power. `gain_db` and `gt_db` use available power, while `gp_db` uses delivered power. `pae_pct` is 100 times fundamental output power minus delivered input power, divided by net DC supply power. `am_pm_deg` gives output voltage phase relative to the incident wave. IMD3 compares the mean of the two third-order product powers with the mean fundamental power. IP3 uses the per-tone intercept extrapolated from that spacing. Unavailable metrics are null in the spectrum and omitted from sweep points.

`.four` analyzes the last period, reporting DC, harmonics 1 through 9, normalized magnitudes and phases, and THD. Fourier phases use the SPICE sine reference. Use `.meas` for `tran`, `dc`, `ac`, `sp` and `hb`. The latter three use frequency in Hz and default to magnitude. Supported probes include `v(a,b)`, `i(V1)`, `db(s(2,1))` and `phase(v(out))`. The `measurements` and `fourier` fields of the statistics file contain numeric results.

```spice
.meas tran hi MAX v(out) FROM=1n TO=4n
.meas tran lo MIN v(out) TD=1n
.meas tran swing PARAM='hi - lo'
.meas tran span PP v(out)
.meas tran eff RMS v(out)
.meas tran mean AVG v(out)
.meas tran sample FIND v(out) AT=3.25n
.meas tran edge FIND v(src) WHEN v(out)=0.1 RISE=2
```

## Circuit adjoints

```sh
rustspice run pa.sp --sp-adjoint --sp-json sp.json --adjoint-params R1.r,C1.c,Xq1a.Nx,Vbias.dc
rustspice run pa.sp --hb-adjoint --hb-json hb.json --hb-adjoint-json gradients.json \
  --hb-adjoint-metrics pae_pct,pout_dbm,max_dt_k --hb-adjoint-peak Xq2a.vce \
  --adjoint-params P1.dbm,P2.z0,T1.td --adjoint-params Xq1a.Nx
```

For each real metric Φ, every row-major `d_phi_dy` pair is
`[∂Φ/∂Re(Y_ab), ∂Φ/∂Im(Y_ab)]`. Multiply by the corresponding real and
imaginary parts of dY/dp and sum both products over entries, blocks and
relevant frequencies. The coordinates refer to the stamp at the indicated
frequency. Apply the Touchstone interpolation weights when varying file
samples. SP treats the RF stamp independently of the DC bias network.
The HB zero bin uses the symmetric real DC conductance. For a file starting
above 20 MHz apply the reader's separate DC extraction rule before chaining.

* `--sp-adjoint` preserves the complex holomorphic `em_adjoints[].ds_dy`
  tensors. `metric_adjoints.frequencies[i].metrics[name]` contains `value`,
  `d_phi_dp` and `d_phi_dy` blocks. Two-port metrics include `s11_db`,
  `s12_db`, `s21_db`, `s22_db`, `rollett_k`, `mag_msg_db` and, with
  `.sp ... 1`, `nf_db`. Undefined logarithms, degenerate K and the MAG
  cusp at K = 1 are omitted. With `--diff-pairs 1:2,3:4`, `sdd21_db`
  uses output pair 2 and input pair 1. Complex mixed-mode sensitivities
  live in `sdd_adjoints[].ds_dy` and `dsdd_dp`. Circuit derivatives
  include the DC operating-point tangent, device noise and Twiss transfer.
* `--hb-adjoint-json PATH` computes and writes `rustspice.hb-adjoint.v1`.
  `--hb-adjoint` embeds the same document in `--hb-json` as `adjoint`.
  Each `metrics[name]` holds `value`, `d_params` and
  `d_em_y[block].harmonics[k].d_phi_dy`. One transpose solve per metric
  shares a single sparse LU or transposed mean-derivative blocks for
  GMRES. `factorizations` counts full HB adjoint factorizations, excluding
  Newton and preconditioner blocks. `wall_ms` is null for deterministic
  output unless `--adjoint-timing` is passed.
* `--hb-adjoint-metrics` selects a comma-separated subset of `pdc_w`,
  `pout_dbm`, `pin_delivered_dbm`, `gain_db`, `gt_db`, `gp_db`, `de_pct`,
  `pae_pct`, `am_pm_deg`, `imd3_dbc`, `oip3_dbm`, `iip3_dbm`, `max_dt_k`,
  `vce_pk` and `vds_pk`. The default includes every applicable metric.
  Voltage peaks use the largest absolute terminal difference across
  devices. `--hb-adjoint-peak Xq2a.vce,Xq1a.vbe,M1.vds` adds per-instance
  keys such as `vce_pk:Xq2a`. `peak_info` gives the device and zero-based
  phase-grid sample index. A tied peak reports one active branch with
  `tied_peak: true`. A unique gradient need not exist there.
* `--adjoint-params` accepts repeated or comma-separated, case-insensitive
  `DEV.PARAM` requests. Use SI units, degrees for phase and dBm for drive.
  Supported examples include `R.r`, `C.c`, `L.l`, `V.dc`, `I.dc`, `P.z0`
  (real part), `P.dbm`, `P.phase`, `P.dbm2`, `P.phase2`, `T.z0`, `T.td`,
  `M.w`, `M.l`, `M.m`, `D.area`, `Q.area`, `Q.m`, and continuous OSDI
  instance parameters. Use flattened names such as `R1_Xmatch.r` or
  declared wrapper parameters such as `Xpa.w`. IHP `Xq1a.Nx` differentiates
  the continuous model expressions, even though final finger counts must
  be integral. Device-law differences use fixed states and preserve the
  topology. A generic `X.m` uses one representative cell with scaled
  terminal currents and independent noise power. Unknown or ambiguous
  requests fail.

## Stepping and tuning

Add up to two nested step cards and optionally one pull card. The following combination generates 11 powers and 25 impedances per power. Use a port with `dbm={PIN_DBM}` on the same deck.

```spice
.step param PIN_DBM -10 10 2
.loadpull port=2 freq=28G vswr_max=4 rings=3 ring_pts=8
```

Other forms include `.step temp list 25 85`, `.step dec param Rbias 3 1k 100k` and `.sourcepull port=1 center=(0,0) radius=0.5 rings=2 ring_pts=8 sweep_pin=-10:0:2`. A source pull keeps the fundamental available power fixed across the grid. Use `harmonic=2` to change only the second-order termination. Each center warm-starts from the previous converged power. The points on one ring run in parallel from the nearest converged inner point and are serialized in angular order. Without a periodic analysis card, a pull uses the last period of the transient. Supply a sufficient explicit `.tran` interval for settling. Inspect `converged` and `soa_violations` at each optimum. Optima are over converged sampled points and can include stressed devices.

## Operating limits

Use `--soa-pdk ihp-sg13g2`, `--soa limits.toml`, or both. Local values override individual preset fields. The built-in values are engineering screening limits. Confirm them against the process and operating conditions before use.

```toml
[npn13G2]
vce_max = 1.7
vce_error = 2.2
vbe_max = 1.1
dt_max = 85.0
area_um2 = 0.4
jc_max_ma_per_um2 = 5.0
```

Set `area_um2` to the appropriate active emitter area when specifying a density limit. Current rules use peak conductive collector or drain current. Voltage limits use peak absolute terminal differences. `max_dt_k` is the maximum sampled thermal rise in kelvin. `phase_deg_or_time_s` is the first-tone phase in HB, time in transient and shooting, and zero at bias. `--strict-soa` returns a failing exit status after saving results when an error threshold is exceeded.
