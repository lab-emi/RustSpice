Small-signal AC analysis request
* bench.id: cap_lang_ana_ac
* bench.group: capability
* bench.title: .ac dec 10 1k 10meg on an RC low-pass (complex sparse MNA G + j*w*C)
* bench.probes: v(out)
* bench.expect: match
* bench.tags: linear, ac
* bench.note: Verified differentially against ngspice-47 across all 41 complex frequency points (Euclidean complex error |z_rs - z_ref| on v(out)).
V1 in 0 DC 1 AC 1
R1 in out 1k
C1 out 0 1n
.ac dec 10 1k 10meg
.end
