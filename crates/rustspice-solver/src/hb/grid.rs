// SPDX-License-Identifier: Apache-2.0
//! Tensor-product phase grid. Real unknowns are packed by harmonic as
//! DC, Re X1, Im X1, ... . Non-DC phasors are peak, cosine referenced.
#![deny(unsafe_code)]
use super::*;
use rayon::prelude::*;

#[derive(Clone, Debug, Serialize)]
pub struct Harmonic {
    pub index: usize,
    pub orders: Vec<i32>,
    pub freq_hz: f64,
}
impl Harmonic {
    pub fn omega(&self) -> Z {
        Z::new(0., TAU * self.freq_hz)
    }
    pub fn start(&self, n: usize) -> usize {
        (2 * self.index).saturating_sub(1) * n
    }
    /// Harmonic zone `|i + j|` of the product `i f1 + j f2`, which selects a
    /// port's `z_hK` or `gamma_hK`. For closely spaced tones the in-band
    /// products such as `2 f1 - f2` lie in zone 1 and share the fundamental
    /// termination, while `f2 - f1` lies in the baseband zone 0.
    pub fn zone(&self) -> usize {
        self.orders.iter().sum::<i32>().unsigned_abs() as usize
    }
}

pub struct Grid {
    pub harmonics: Vec<Harmonic>,
    pub n: usize,
    pub count: usize,
    pub n1: usize,
    pub n2: usize,
    slots: Vec<(usize, usize)>,
}

pub(super) fn radix2(z: &mut [Z], inverse: bool) {
    let n = z.len();
    if n < 2 {
        return;
    }
    for i in 1..n {
        let j = i.reverse_bits() >> (usize::BITS - n.trailing_zeros());
        if i < j {
            z.swap(i, j)
        }
    }
    let mut m = 2;
    while m <= n {
        let rot = Z::from_polar(1., if inverse { TAU } else { -TAU } / m as f64);
        for chunk in z.chunks_exact_mut(m) {
            let (a, b) = chunk.split_at_mut(m / 2);
            let mut w = Z::ONE;
            for (u, v) in a.iter_mut().zip(b) {
                let t = w * *v;
                *v = *u - t;
                *u += t;
                w *= rot;
            }
        }
        m *= 2;
    }
}

impl Grid {
    pub fn new(spec: &Hb, n: usize, limits: &ResourceLimits) -> SimResult<Self> {
        if !(1..=2).contains(&spec.tones.len())
            || spec.nharm.len() != spec.tones.len()
            || spec.tones.iter().any(|f| !f.is_finite() || *f <= 0.)
            || spec.nharm.iter().any(|&k| !(1..=1024).contains(&k))
            || !(1..=64).contains(&spec.oversample)
            || spec.maxorder == 0
        {
            return Err(bad("invalid HB grid"));
        }
        let size = |k: usize| ((2 * k + 1) * spec.oversample).next_power_of_two();
        let n1 = size(spec.nharm[0]);
        let n2 = spec.nharm.get(1).copied().map_or(1, size);
        let count = n1 * n2;
        limits.check_points("hb_phase_grid", count as f64, 8 * n)?;
        let mut harmonics = Vec::new();
        let a = spec.nharm[0] as i32;
        let b = spec.nharm.get(1).copied().unwrap_or(0) as i32;
        for i in -a..=a {
            for j in -b..=b {
                if (i.abs() + j.abs()) as usize > spec.maxorder {
                    continue;
                }
                let f =
                    i as f64 * spec.tones[0] + j as f64 * spec.tones.get(1).copied().unwrap_or(0.);
                if f == 0. && (i != 0 || j != 0) {
                    return Err(bad("dependent tones in HB basis, use a single fundamental"));
                }
                if f >= 0. {
                    harmonics.push(Harmonic {
                        index: 0,
                        orders: [i, j][..spec.tones.len()].to_vec(),
                        freq_hz: f,
                    });
                }
            }
        }
        harmonics.sort_by(|x, y| x.freq_hz.total_cmp(&y.freq_hz));
        if harmonics.windows(2).any(|p| p[0].freq_hz == p[1].freq_hz) {
            return Err(bad(
                "duplicate harmonic frequency, use a single fundamental",
            ));
        }
        for (k, h) in harmonics.iter_mut().enumerate() {
            h.index = k;
        }
        let mut g = Self {
            harmonics,
            n,
            count,
            n1,
            n2,
            slots: vec![],
        };
        g.slots = g
            .harmonics
            .iter()
            .map(|h| {
                (
                    g.slot(h, &g.harmonics[0], 1),
                    g.slot(&g.harmonics[0], h, -1),
                )
            })
            .collect();
        Ok(g)
    }
    pub fn dim(&self) -> usize {
        self.n * (2 * self.harmonics.len() - 1)
    }
    pub fn slot(&self, a: &Harmonic, b: &Harmonic, sgn: i32) -> usize {
        let idx = |i, m: usize| {
            (a.orders.get(i).copied().unwrap_or(0) + sgn * b.orders.get(i).copied().unwrap_or(0))
                .rem_euclid(m as i32) as usize
        };
        idx(0, self.n1) + self.n1 * idx(1, self.n2)
    }
    pub fn transform(&self, z: &mut [Z], inverse: bool) {
        for row in z.chunks_exact_mut(self.n1) {
            radix2(row, inverse)
        }
        if self.n2 > 1 {
            let mut col = vec![Z::ZERO; self.n2];
            for i in 0..self.n1 {
                for (j, v) in col.iter_mut().enumerate() {
                    *v = z[i + self.n1 * j]
                }
                radix2(&mut col, inverse);
                for (j, v) in col.iter().enumerate() {
                    z[i + self.n1 * j] = *v
                }
            }
        }
        if !inverse {
            for v in z {
                *v /= self.count as f64;
            }
        }
    }
    pub fn read(&self, x: &[f64], h: &Harmonic, r: usize) -> Z {
        let k = h.start(self.n) + r;
        Z::new(x[k], if h.index == 0 { 0. } else { x[k + self.n] })
    }
    pub fn add(&self, x: &mut [f64], h: &Harmonic, r: usize, v: Z) {
        let k = h.start(self.n) + r;
        x[k] += v.re;
        if h.index != 0 {
            x[k + self.n] += v.im
        }
    }
    pub fn samples(&self, x: &[f64]) -> Vec<Vec<f64>> {
        let column = |r| {
            let mut z = vec![Z::ZERO; self.count];
            z[0] = Z::new(x[r], 0.);
            for (h, &(p, m)) in self.harmonics.iter().zip(&self.slots).skip(1) {
                z[p] = self.read(x, h, r) * 0.5;
                z[m] = z[p].conj();
            }
            self.transform(&mut z, true);
            z
        };
        let cols: Vec<_> = if self.n * self.count > 4096 {
            (0..self.n).into_par_iter().map(column).collect()
        } else {
            (0..self.n).map(column).collect()
        };
        (0..self.count)
            .map(|t| cols.iter().map(|c| c[t].re).collect())
            .collect()
    }
    pub fn project(&self, iq: &[Vec<Z>], out: &mut [f64]) {
        let mut i = vec![Z::ZERO; self.count];
        let mut q = i.clone();
        for r in 0..self.n {
            for (t, s) in iq.iter().enumerate() {
                i[t] = s[r].re.into();
                q[t] = s[r].im.into()
            }
            self.transform(&mut i, false);
            self.transform(&mut q, false);
            out[r] += i[0].re;
            for (h, &(p, _)) in self.harmonics.iter().zip(&self.slots).skip(1) {
                self.add(out, h, r, 2. * (i[p] + h.omega() * q[p]));
            }
        }
    }
}
