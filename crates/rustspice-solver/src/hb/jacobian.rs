// SPDX-License-Identifier: Apache-2.0
//! Real conversion matrix and matrix-free, right-preconditioned GMRES.
#![deny(unsafe_code)]
use super::*;
use devices::Entry;
use faer::{prelude::*, sparse::SparseColMat};

pub struct Jacobian<'a> {
    pub grid: &'a Grid,
    pub linear: &'a [Vec<Entry>],
    /// For each phase, sparse (row, column, G + j C).
    pub samples: Vec<Vec<Entry>>,
}
type Lu = faer::sparse::linalg::solvers::Lu<usize, f64>;
type Blocks = Vec<(usize, usize, Lu)>;
pub(super) enum Transpose {
    Direct(Box<Lu>),
    Iterative(Blocks),
}

fn block_solve(factors: &Blocks, v: &[f64]) -> Vec<f64> {
    let mut x = vec![0.; v.len()];
    for (i, n, lu) in factors {
        x[*i..i + n].copy_from_slice(&solve(lu, &v[*i..i + n]));
    }
    x
}

fn transpose(t: &mut [Triplet]) {
    for (r, c, _) in t {
        std::mem::swap(r, c);
    }
}

impl Transpose {
    pub fn solve(&self, jac: &Jacobian<'_>, rhs: &[f64]) -> SimResult<Vec<f64>> {
        match self {
            Self::Direct(lu) => Ok(solve(lu, rhs)),
            Self::Iterative(factors) => {
                // Transpose the right-preconditioned forward operator as a
                // whole. Left preconditioning equilibrates KCL and branch
                // equations before testing convergence on voltage peaks.
                let scaled = block_solve(factors, rhs);
                gmres(
                    &scaled,
                    |v| block_solve(factors, &jac.apply_transpose(v)),
                    <[f64]>::to_vec,
                    5e-14 * norm(&scaled) + 1e-25,
                )
            }
        }
    }
}
type Triplet = (usize, usize, f64);

fn block(t: &mut Vec<Triplet>, r: usize, c: usize, n: usize, v: Z, dc: bool) {
    if v.re != 0. {
        t.push((r, c, v.re));
        if !dc {
            t.push((r + n, c + n, v.re))
        }
    }
    if !dc && v.im != 0. {
        t.push((r + n, c, v.im));
        t.push((r, c + n, -v.im))
    }
}

pub fn linear_product(grid: &Grid, linear: &[Vec<Entry>], v: &[f64]) -> Vec<f64> {
    let mut y = vec![0.; v.len()];
    for (h, a) in grid.harmonics.iter().zip(linear) {
        for &(r, c, z) in a {
            grid.add(&mut y, h, r, z * grid.read(v, h, c))
        }
    }
    y
}
fn factor(n: usize, t: &[Triplet]) -> SimResult<faer::sparse::linalg::solvers::Lu<usize, f64>> {
    SparseColMat::<usize, f64>::try_new_from_triplets(n, n, t)
        .map_err(|_| bad("cannot allocate HB matrix"))?
        .sp_lu()
        .map_err(|_| SimError::SingularMatrix { index: 0 })
}
fn solve(lu: &faer::sparse::linalg::solvers::Lu<usize, f64>, rhs: &[f64]) -> Vec<f64> {
    let x = lu.solve(faer::Col::from_fn(rhs.len(), |i| rhs[i]));
    x.as_slice().to_vec()
}
impl Jacobian<'_> {
    pub fn apply(&self, v: &[f64]) -> Vec<f64> {
        let g = self.grid;
        let mut out = linear_product(g, self.linear, v);
        let voltages = g.samples(v);
        let iq = self
            .samples
            .iter()
            .zip(voltages)
            .map(|(entries, x)| {
                let mut y = vec![Z::ZERO; g.n];
                for &(r, c, value) in entries {
                    y[r] += value * x[c]
                }
                y
            })
            .collect::<Vec<_>>();
        g.project(&iq, &mut out);
        out
    }
    /// Transpose in the Euclidean coordinates of the packed *real* system.
    /// Projection contributes 2/N on positive bins, 1/N on DC. Synthesis
    /// contributes N/2 and N respectively, so the common N cancels.
    pub fn apply_transpose(&self, w: &[f64]) -> Vec<f64> {
        let g = self.grid;
        let mut out = vec![0.; w.len()];
        let mut current = w.to_vec();
        let mut charge = vec![0.; w.len()];
        for (h, a) in g.harmonics.iter().zip(self.linear) {
            for &(r, c, z) in a {
                g.add(&mut out, h, c, z.conj() * g.read(w, h, r));
            }
            if h.index != 0 {
                for r in 0..g.n {
                    let v = g.read(w, h, r);
                    g.add(&mut current, h, r, v);
                    g.add(&mut charge, h, r, -2. * h.omega() * v);
                }
            }
        }
        let mut volts = vec![vec![Z::ZERO; g.n]; g.count];
        for (((entries, i), q), v) in self
            .samples
            .iter()
            .zip(g.samples(&current))
            .zip(g.samples(&charge))
            .zip(&mut volts)
        {
            for &(r, c, d) in entries {
                v[c].re += d.re * i[r] + d.im * q[r];
            }
        }
        let mut nonlinear = vec![0.; w.len()];
        g.project(&volts, &mut nonlinear);
        for (k, (y, z)) in out.iter_mut().zip(nonlinear).enumerate() {
            *y += if k < g.n { z } else { 0.5 * z };
        }
        out
    }

    pub fn factor_transpose(&self, iterative: bool) -> SimResult<Transpose> {
        if iterative {
            Ok(Transpose::Iterative(self.mean_blocks(true)?))
        } else {
            let mut t = self.assemble();
            transpose(&mut t);
            Ok(Transpose::Direct(Box::new(factor(self.grid.dim(), &t)?)))
        }
    }
    /// A positive input bin contributes both X_l and conjugate(X_l).
    /// The output multiplier j omega_k acts *after* charge conversion.
    pub fn assemble(&self) -> Vec<Triplet> {
        let g = self.grid;
        let n = g.n;
        let mut t = Vec::new();
        for (h, a) in g.harmonics.iter().zip(self.linear) {
            let offset = h.start(n);
            for &(r, c, z) in a {
                block(&mut t, offset + r, offset + c, n, z, h.index == 0)
            }
        }
        let mut series = BTreeMap::new();
        for (i, s) in self.samples.iter().enumerate() {
            for &(r, c, z) in s {
                series
                    .entry((r, c))
                    .or_insert_with(|| vec![Z::ZERO; g.count])[i] += z;
            }
        }
        for ((r, c), mut conductance) in series {
            let mut cap = conductance
                .iter()
                .map(|z| Z::new(z.im, 0.))
                .collect::<Vec<_>>();
            for z in &mut conductance {
                z.im = 0.;
            }
            g.transform(&mut conductance, false);
            g.transform(&mut cap, false);
            for k in &g.harmonics {
                let row = k.start(n) + r;
                for l in &g.harmonics {
                    let col = l.start(n) + c;
                    let coefficient = |sgn| {
                        let p = g.slot(k, l, sgn);
                        conductance[p] + k.omega() * cap[p]
                    };
                    let a = coefficient(-1);
                    let b = if l.index == 0 {
                        Z::ZERO
                    } else {
                        coefficient(1)
                    };
                    let scale = match (k.index == 0, l.index == 0) {
                        (true, false) => 0.5,
                        (false, true) => 2.,
                        _ => 1.,
                    };
                    let re = (a + b) * scale;
                    let im = Z::I * (a - b) * scale;
                    if re.re != 0. {
                        t.push((row, col, re.re))
                    }
                    if k.index != 0 && re.im != 0. {
                        t.push((row + n, col, re.im))
                    }
                    if l.index != 0 && im.re != 0. {
                        t.push((row, col + n, im.re))
                    }
                    if k.index != 0 && l.index != 0 && im.im != 0. {
                        t.push((row + n, col + n, im.im))
                    }
                }
            }
        }
        t
    }
    pub fn direct(&self, rhs: &[f64]) -> SimResult<Vec<f64>> {
        let lu = factor(rhs.len(), &self.assemble())?;
        Ok(solve(&lu, rhs))
    }
    pub fn gmres(&self, rhs: &[f64]) -> SimResult<Vec<f64>> {
        let factors = self.mean_blocks(false)?;
        gmres(
            rhs,
            |x| self.apply(x),
            |x| block_solve(&factors, x),
            1e-10 * norm(rhs) + 1e-14,
        )
    }
    fn mean_blocks(&self, transposed: bool) -> SimResult<Blocks> {
        let g = self.grid;
        let mut mean = BTreeMap::new();
        for sample in &self.samples {
            for &(r, c, z) in sample {
                *mean.entry((r, c)).or_insert(Z::ZERO) += z / g.count as f64;
            }
        }
        let mut factors = Vec::new();
        for (h, a) in g.harmonics.iter().zip(self.linear) {
            let dc = h.index == 0;
            let mut t = Vec::new();
            for &(r, c, z) in a {
                block(&mut t, r, c, g.n, z, dc)
            }
            for (&(r, c), z) in &mean {
                block(&mut t, r, c, g.n, Z::new(z.re, h.omega().im * z.im), dc)
            }
            let size = if dc { g.n } else { 2 * g.n };
            if transposed {
                transpose(&mut t);
            }
            factors.push((h.start(g.n), size, factor(size, &t)?));
        }
        Ok(factors)
    }
}
fn dot(x: &[f64], y: &[f64]) -> f64 {
    x.iter().zip(y).map(|(a, b)| a * b).sum()
}
fn axpy(y: &mut [f64], a: f64, x: &[f64]) {
    for (v, w) in y.iter_mut().zip(x) {
        *v += a * w;
    }
}
fn norm(x: &[f64]) -> f64 {
    dot(x, x).sqrt()
}
fn gmres(
    rhs: &[f64],
    apply: impl Fn(&[f64]) -> Vec<f64>,
    precondition: impl Fn(&[f64]) -> Vec<f64>,
    tol: f64,
) -> SimResult<Vec<f64>> {
    let m = 48.min(rhs.len());

    let mut x = vec![0.; rhs.len()];
    for _ in 0..12 {
        let mut r = rhs.to_vec();
        axpy(&mut r, -1., &apply(&x));
        let beta = norm(&r);
        if beta < tol {
            return Ok(x);
        }
        for v in &mut r {
            *v /= beta;
        }
        let mut basis = vec![r];
        let mut h = vec![vec![0.; m]; m + 1];
        let mut rot: Vec<(f64, f64)> = Vec::new();
        let mut y = vec![0.; m + 1];
        y[0] = beta;
        for j in 0..m {
            let mut w = apply(&precondition(&basis[j]));
            for _ in 0..2 {
                for (i, q) in basis.iter().enumerate() {
                    let v = dot(q, &w);
                    h[i][j] += v;
                    axpy(&mut w, -v, q)
                }
            }
            let d = norm(&w);
            h[j + 1][j] = d;
            for (i, &(c, s)) in rot.iter().enumerate() {
                let (u, v) = (h[i][j], h[i + 1][j]);
                h[i][j] = c * u + s * v;
                h[i + 1][j] = c * v - s * u;
            }
            let len = h[j][j].hypot(d);
            if len == 0. {
                return Err(bad("singular HB Krylov basis"));
            }
            let (c, s) = (h[j][j] / len, d / len);
            rot.push((c, s));
            h[j][j] = len;
            y[j + 1] = -s * y[j];
            y[j] *= c;
            if y[j + 1].abs() < tol || d == 0. {
                break;
            }
            for v in &mut w {
                *v /= d;
            }
            basis.push(w);
        }
        let p = rot.len();
        let mut delta = vec![0.; rhs.len()];
        for i in (0..p).rev() {
            for j in i + 1..p {
                y[i] -= h[i][j] * y[j];
            }
            y[i] /= h[i][i];
            axpy(&mut delta, y[i], &basis[i]);
        }
        axpy(&mut x, 1., &precondition(&delta));
    }
    Err(bad("restarted HB GMRES failed to converge"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn transpose_dot_product_on_both_phase_grids() {
        for tones in [vec![2.], vec![2., 2.01]] {
            let spec = Hb {
                nharm: vec![3; tones.len()],
                tones,
                maxorder: 5,
                oversample: 2,
            };
            let grid = Grid::new(&spec, 3, &ResourceLimits::default()).unwrap();
            let linear = vec![
                vec![(0, 1, Z::new(0.3, -0.5)), (2, 0, Z::new(-1., 0.2))];
                grid.harmonics.len()
            ];
            let samples = (0..grid.count)
                .map(|t| {
                    vec![
                        (1, 0, Z::new((t as f64).sin(), 0.02)),
                        (0, 2, Z::new(1.3, 0.03 * (t as f64).cos())),
                    ]
                })
                .collect();
            let jac = Jacobian {
                grid: &grid,
                linear: &linear,
                samples,
            };
            let x = (0..grid.dim())
                .map(|i| (i as f64 * 1.1).sin())
                .collect::<Vec<_>>();
            let y = (0..grid.dim())
                .map(|i| (i as f64 * 0.7).cos())
                .collect::<Vec<_>>();
            let error = (dot(&y, &jac.apply(&x)) - dot(&jac.apply_transpose(&y), &x)).abs();
            eprintln!("{} tones: {error:e}", spec.tones.len());
            assert!(error < 1e-12);
        }
    }
}
