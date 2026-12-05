Noise analysis request
* bench.id: cap_lang_ana_noise
* bench.group: capability
* bench.title: .noise v(out) V1 dec 10 1k 10meg (adjoint thermal/shot spectral density)
* bench.probes: onoise_spectrum, inoise_spectrum
* bench.expect: match
* bench.tags: linear, noise
* bench.note: Verified differentially against ngspice-47 across all 41 frequency points on onoise_spectrum and inoise_spectrum (adjoint complex solve on Y(j*w)^T).
V1 in 0 DC 1 AC 1
R1 in out 1k
C1 out 0 1n
.noise v(out) V1 dec 10 1k 10meg
.end
