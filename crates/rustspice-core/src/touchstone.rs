//! Touchstone v1 / v2 linear multi-port network parser (`.s1p`, `.s2p`, ..., `.sNp`)
//! and exact frequency-domain admittance conversion $S(\omega) \to Y(\omega)$ for RF co-simulation.

use std::fs;
use std::path::Path;

use crate::error::{SimError, SimResult};

/// Complex scalar `(re, im)` used by Touchstone network matrices.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct C64 {
    pub re: f64,
    pub im: f64,
}

impl std::ops::Add for C64 {
    type Output = Self;
    #[inline]
    fn add(self, o: Self) -> Self {
        Self::new(self.re + o.re, self.im + o.im)
    }
}

impl std::ops::Sub for C64 {
    type Output = Self;
    #[inline]
    fn sub(self, o: Self) -> Self {
        Self::new(self.re - o.re, self.im - o.im)
    }
}

impl std::ops::Mul for C64 {
    type Output = Self;
    #[inline]
    fn mul(self, o: Self) -> Self {
        Self::new(
            self.re * o.re - self.im * o.im,
            self.re * o.im + self.im * o.re,
        )
    }
}

impl std::ops::Div for C64 {
    type Output = Self;
    #[inline]
    fn div(self, o: Self) -> Self {
        let d = o.re * o.re + o.im * o.im;
        if d <= 0.0 {
            return Self::new(0.0, 0.0);
        }
        Self::new(
            (self.re * o.re + self.im * o.im) / d,
            (self.im * o.re - self.re * o.im) / d,
        )
    }
}

impl C64 {
    #[inline]
    pub const fn new(re: f64, im: f64) -> Self {
        Self { re, im }
    }

    #[inline]
    pub fn scale(self, s: f64) -> Self {
        Self::new(self.re * s, self.im * s)
    }

    #[inline]
    pub fn norm_sq(self) -> f64 {
        self.re * self.re + self.im * self.im
    }

    #[inline]
    pub fn norm(self) -> f64 {
        self.re.hypot(self.im)
    }
}

/// Parsed, frequency-sorted linear $N$-port network stored in exact admittance form $Y(\omega)$ (S).
#[derive(Clone, Debug, PartialEq)]
pub struct TouchstoneNetwork {
    /// Number of electrical ports $N \ge 1$.
    pub num_ports: usize,
    /// Per-port reference impedance $Z_{0,p}$ ($\Omega$) from the Touchstone file.
    pub z0_ohm: Vec<f64>,
    /// Strictly ascending frequency samples (Hz).
    pub frequencies_hz: Vec<f64>,
    /// Row-major $N \times N$ complex admittance matrices $Y(f_k)$ in Siemens (`[freq_idx][r * n + c]`).
    pub y_matrices: Vec<Vec<(f64, f64)>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ParamKind {
    S,
    Y,
    Z,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DataFmt {
    Ri,
    Ma,
    Db,
}

impl TouchstoneNetwork {
    /// Loads and parses a Touchstone v1 or v2 file from disk.
    pub fn load_file(path: &Path) -> SimResult<Self> {
        let content = fs::read_to_string(path).map_err(|e| {
            SimError::TopologyError(format!(
                "Failed to read Touchstone file `{}`: {e}",
                path.display()
            ))
        })?;
        let hint_ports = infer_ports_from_extension(path);
        Self::parse_str(&content, hint_ports).map_err(|e| match e {
            SimError::TopologyError(msg) => {
                SimError::TopologyError(format!("Touchstone `{}`: {msg}", path.display()))
            }
            other => other,
        })
    }

    /// Parses Touchstone v1 or v2 text into exact complex admittance matrices $Y(f)$.
    pub fn parse_str(text: &str, hint_ports: Option<usize>) -> SimResult<Self> {
        let mut freq_scale = 1.0e9_f64;
        let mut param_kind = ParamKind::S;
        let mut fmt = DataFmt::Ma;
        let mut default_r = 50.0_f64;
        let mut num_ports = hint_ports;
        let mut v2_ref: Option<Vec<f64>> = None;
        let mut two_port_order_21_12 = true;
        let mut tokens: Vec<f64> = Vec::new();
        let mut in_v2_network_data = false;
        let mut is_v2 = false;

        for raw_line in text.lines() {
            let line = raw_line.split('!').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            if let Some(opt) = line.strip_prefix('#') {
                let parts: Vec<String> = opt
                    .split_whitespace()
                    .map(str::to_ascii_uppercase)
                    .collect();
                let mut i = 0;
                while i < parts.len() {
                    match parts[i].as_str() {
                        "HZ" => freq_scale = 1.0,
                        "KHZ" => freq_scale = 1.0e3,
                        "MHZ" => freq_scale = 1.0e6,
                        "GHZ" => freq_scale = 1.0e9,
                        "S" => param_kind = ParamKind::S,
                        "Y" => param_kind = ParamKind::Y,
                        "Z" => param_kind = ParamKind::Z,
                        "RI" => fmt = DataFmt::Ri,
                        "MA" => fmt = DataFmt::Ma,
                        "DB" => fmt = DataFmt::Db,
                        "R" => {
                            if let Some(r_str) = parts.get(i + 1) {
                                if let Ok(r) = r_str.parse::<f64>() {
                                    if r.is_finite() && r > 0.0 {
                                        default_r = r;
                                    }
                                    i += 1;
                                }
                            }
                        }
                        _ => {}
                    }
                    i += 1;
                }
                continue;
            }
            if line.starts_with('[') {
                is_v2 = true;
                let upper = line.to_ascii_uppercase();
                if upper.starts_with("[NUMBER OF PORTS]") {
                    if let Some(rest) = line.split(']').nth(1) {
                        if let Ok(n) = rest.trim().parse::<usize>() {
                            num_ports = Some(n);
                        }
                    }
                } else if upper.starts_with("[TWO-PORT DATA ORDER]") {
                    if upper.contains("12_21") {
                        two_port_order_21_12 = false;
                    } else if upper.contains("21_12") {
                        two_port_order_21_12 = true;
                    }
                } else if upper.starts_with("[REFERENCE]") {
                    if let Some(rest) = line.split(']').nth(1) {
                        let vals: Vec<f64> = rest
                            .split_whitespace()
                            .filter_map(|s| s.parse::<f64>().ok())
                            .collect();
                        if !vals.is_empty() {
                            v2_ref = Some(vals);
                        }
                    }
                } else if upper.starts_with("[NETWORK DATA]") {
                    in_v2_network_data = true;
                } else if upper.starts_with("[END]") {
                    break;
                }
                continue;
            }
            if is_v2 && !in_v2_network_data {
                continue;
            }
            for tok in line.split_whitespace() {
                let v = tok.parse::<f64>().map_err(|_| {
                    SimError::TopologyError(format!(
                        "invalid numeric token `{tok}` in Touchstone data"
                    ))
                })?;
                if !v.is_finite() {
                    return Err(SimError::TopologyError(
                        "non-finite value in Touchstone data".to_string(),
                    ));
                }
                tokens.push(v);
            }
        }

        let n = num_ports.ok_or_else(|| {
            SimError::TopologyError(
                "cannot determine Touchstone port count (use .sNp extension or [Number of Ports])"
                    .to_string(),
            )
        })?;
        if n == 0 || n > 32 {
            return Err(SimError::TopologyError(format!(
                "unsupported Touchstone port count {n} (expected 1..=32)"
            )));
        }

        let z0_ohm = if let Some(r) = v2_ref {
            if r.len() == n {
                r
            } else {
                vec![r.first().copied().unwrap_or(default_r); n]
            }
        } else {
            vec![default_r; n]
        };

        let stride = 1 + 2 * n * n;
        if tokens.is_empty() || !tokens.len().is_multiple_of(stride) {
            return Err(SimError::TopologyError(format!(
                "token count {} is not a positive multiple of stride {} for {n}-port network",
                tokens.len(),
                stride
            )));
        }

        let n_freqs = tokens.len() / stride;
        let mut records: Vec<(f64, Vec<(f64, f64)>)> = Vec::with_capacity(n_freqs);
        for fi in 0..n_freqs {
            let base = fi * stride;
            let f_hz = tokens[base] * freq_scale;
            let mut mat = vec![C64::default(); n * n];
            let mut k = base + 1;
            for r in 0..n {
                for c in 0..n {
                    let a = tokens[k];
                    let b = tokens[k + 1];
                    k += 2;
                    let val = match fmt {
                        DataFmt::Ri => C64::new(a, b),
                        DataFmt::Ma => {
                            let (s, cs) = b.to_radians().sin_cos();
                            C64::new(a * cs, a * s)
                        }
                        DataFmt::Db => {
                            let mag = 10.0_f64.powf(a / 20.0);
                            let (s, cs) = b.to_radians().sin_cos();
                            C64::new(mag * cs, mag * s)
                        }
                    };
                    mat[r * n + c] = val;
                }
            }
            if n == 2 && two_port_order_21_12 {
                // Touchstone 2-port row order: P11 P21 P12 P22 -> swap indices (0,1) and (1,0).
                mat.swap(1, 2);
            }

            let y_c = match param_kind {
                ParamKind::Y => mat,
                ParamKind::Z => invert_complex_matrix(&mat, n).ok_or_else(|| {
                    SimError::TopologyError(format!("singular Z-parameter matrix at f={f_hz:e} Hz"))
                })?,
                ParamKind::S => s_to_y(&mat, n, &z0_ohm).ok_or_else(|| {
                    SimError::TopologyError(format!(
                        "singular (I + S) matrix during S->Y conversion at f={f_hz:e} Hz"
                    ))
                })?,
            };
            records.push((f_hz, y_c.into_iter().map(|v| (v.re, v.im)).collect()));
        }

        records.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut frequencies_hz = Vec::with_capacity(records.len());
        let mut y_matrices = Vec::with_capacity(records.len());
        for (f, y) in records {
            frequencies_hz.push(f);
            y_matrices.push(y);
        }

        Ok(Self {
            num_ports: n,
            z0_ohm,
            frequencies_hz,
            y_matrices,
        })
    }

    /// Constructs a [`TouchstoneNetwork`] directly from in-memory frequency samples and $Y(\omega)$ matrices.
    pub fn from_y_data(
        num_ports: usize,
        z0_ohm: Vec<f64>,
        frequencies_hz: Vec<f64>,
        y_matrices: Vec<Vec<(f64, f64)>>,
    ) -> Self {
        Self {
            num_ports,
            z0_ohm,
            frequencies_hz,
            y_matrices,
        }
    }

    /// Evaluates interpolated complex admittance matrix $Y(f)$ (row-major $N \times N$, Siemens)
    /// at arbitrary frequency `freq_hz`.
    pub fn eval_y(&self, freq_hz: f64) -> Vec<(f64, f64)> {
        let n_f = self.frequencies_hz.len();
        if n_f == 1 || freq_hz <= self.frequencies_hz[0] {
            return self.y_matrices[0].clone();
        }
        if freq_hz >= self.frequencies_hz[n_f - 1] {
            return self.y_matrices[n_f - 1].clone();
        }
        let idx = match self
            .frequencies_hz
            .binary_search_by(|f| f.total_cmp(&freq_hz))
        {
            Ok(i) => return self.y_matrices[i].clone(),
            Err(i) => i - 1,
        };
        let f0 = self.frequencies_hz[idx];
        let f1 = self.frequencies_hz[idx + 1];
        let t = if f1 > f0 {
            ((freq_hz - f0) / (f1 - f0)).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let y0 = &self.y_matrices[idx];
        let y1 = &self.y_matrices[idx + 1];
        y0.iter()
            .zip(y1.iter())
            .map(|(&(r0, i0), &(r1, i1))| (r0 + t * (r1 - r0), i0 + t * (i1 - i0)))
            .collect()
    }

    /// Extracts a physically passive real DC conductance matrix $G_{\text{dc}}$ ($N \times N$) for
    /// `.op` operating-point bias conduction through passive EM structures (inductors, lines, vias).
    pub fn dc_conductance_matrix(&self) -> Vec<f64> {
        let n = self.num_ports;
        let f0 = self.frequencies_hz[0];
        let y0 = &self.y_matrices[0];

        // If the network already starts near DC (<= 20 MHz), Re(Y(f_min)) directly captures DC resistance.
        if f0 <= 2.0e7 || n != 2 {
            let mut g = vec![0.0_f64; n * n];
            for r in 0..n {
                for c in 0..n {
                    g[r * n + c] = 0.5 * (y0[r * n + c].0 + y0[c * n + r].0);
                }
            }
            return g;
        }

        // For 2-port Touchstone files starting at GHz frequencies (e.g. 1 GHz):
        // Check series admittance Y_ser = -Y_12. If Im(Y_ser) < 0 (inductive branch, e.g. spiral
        // inductor, bondwire, microstrip), recover true DC resistance R_dc = Re(1 / Y_ser)!
        let y11 = C64::new(y0[0].0, y0[0].1);
        let y12 = C64::new(0.5 * (y0[1].0 + y0[2].0), 0.5 * (y0[1].1 + y0[2].1));
        let y22 = C64::new(y0[3].0, y0[3].1);
        let y_ser = y12.scale(-1.0);
        if y_ser.norm() > 1.0e-5 && y_ser.im < 0.0 {
            let z_ser = C64::new(1.0, 0.0) / y_ser;
            if z_ser.re.is_finite() && z_ser.re > 0.0 {
                let r_dc = z_ser.re.max(1.0e-3);
                let g_ser = 1.0 / r_dc;
                // Capacitive shunt branches (Im(Y_sh) > 0, e.g. oxide/substrate coupling of an
                // insulated spiral or microstrip at GHz) are open circuits at DC (G_dc = 0).
                let y_sh1 = y11 + y12;
                let y_sh2 = y22 + y12;
                let g_sh1 = if y_sh1.im > 0.0 {
                    0.0
                } else {
                    y_sh1.re.max(0.0)
                };
                let g_sh2 = if y_sh2.im > 0.0 {
                    0.0
                } else {
                    y_sh2.re.max(0.0)
                };
                return vec![g_ser + g_sh1, -g_ser, -g_ser, g_ser + g_sh2];
            }
        }

        // Capacitive / open-circuit DC block: use passive real part of lowest-frequency admittance.
        let mut g = vec![0.0_f64; 4];
        g[0] = y11.re.max(0.0);
        g[1] = y12.re;
        g[2] = y12.re;
        g[3] = y22.re.max(0.0);
        g
    }
}

fn infer_ports_from_extension(path: &Path) -> Option<usize> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    if ext.starts_with('s') && ext.ends_with('p') && ext.len() >= 3 {
        ext[1..ext.len() - 1].parse::<usize>().ok()
    } else {
        None
    }
}

/// Exact multi-port conversion $Y = Y_0^{1/2} (I - S) (I + S)^{-1} Y_0^{1/2}$.
pub fn s_to_y(s: &[C64], n: usize, z0_ohm: &[f64]) -> Option<Vec<C64>> {
    let mut i_plus_s = vec![C64::default(); n * n];
    let mut i_minus_s = vec![C64::default(); n * n];
    for r in 0..n {
        for c in 0..n {
            let id = if r == c { 1.0 } else { 0.0 };
            let sv = s[r * n + c];
            i_plus_s[r * n + c] = C64::new(id + sv.re, sv.im);
            i_minus_s[r * n + c] = C64::new(id - sv.re, -sv.im);
        }
    }
    let inv = invert_complex_matrix(&i_plus_s, n)?;
    let mut y = vec![C64::default(); n * n];
    for r in 0..n {
        let sr = 1.0 / z0_ohm[r].max(1.0e-12).sqrt();
        for c in 0..n {
            let sc = 1.0 / z0_ohm[c].max(1.0e-12).sqrt();
            let mut acc = C64::default();
            for k in 0..n {
                acc = acc + (i_minus_s[r * n + k] * inv[k * n + c]);
            }
            y[r * n + c] = acc.scale(sr * sc);
        }
    }
    Some(y)
}

/// Partial-pivoting Gauss-Jordan complex matrix inversion (`n <= 32`).
fn invert_complex_matrix(a: &[C64], n: usize) -> Option<Vec<C64>> {
    let mut aug = vec![C64::default(); n * 2 * n];
    for r in 0..n {
        for c in 0..n {
            aug[r * 2 * n + c] = a[r * n + c];
        }
        aug[r * 2 * n + n + r] = C64::new(1.0, 0.0);
    }
    for col in 0..n {
        let mut piv = col;
        let mut best = aug[col * 2 * n + col].norm_sq();
        for r in (col + 1)..n {
            let cand = aug[r * 2 * n + col].norm_sq();
            if cand > best {
                best = cand;
                piv = r;
            }
        }
        if best <= 1.0e-30 {
            return None;
        }
        if piv != col {
            for j in 0..(2 * n) {
                aug.swap(col * 2 * n + j, piv * 2 * n + j);
            }
        }
        let diag = aug[col * 2 * n + col];
        for j in 0..(2 * n) {
            aug[col * 2 * n + j] = aug[col * 2 * n + j] / diag;
        }
        for r in 0..n {
            if r == col {
                continue;
            }
            let factor = aug[r * 2 * n + col];
            if factor.norm_sq() == 0.0 {
                continue;
            }
            for j in 0..(2 * n) {
                let sub = factor * aug[col * 2 * n + j];
                aug[r * 2 * n + j] = aug[r * 2 * n + j] - sub;
            }
        }
    }
    let mut inv = vec![C64::default(); n * n];
    for r in 0..n {
        for c in 0..n {
            inv[r * n + c] = aug[r * 2 * n + n + c];
        }
    }
    Some(inv)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_2port_touchstone_v1_series_rl_and_extracts_exact_y_and_dc() {
        // Series R = 2 Ohm, L = 1 nH at f = 1 GHz and 2 GHz on Z0 = 50 Ohm
        let z0 = 50.0_f64;
        let r = 2.0_f64;
        let l = 1.0e-9_f64;
        let mut lines = vec!["# GHZ S RI R 50".to_string()];
        for f_ghz in [1.0_f64, 2.0_f64] {
            let w = 2.0 * std::f64::consts::PI * f_ghz * 1.0e9;
            let zs = C64::new(r, w * l);
            let denom = zs + C64::new(2.0 * z0, 0.0);
            let s11 = zs / denom;
            let s21 = C64::new(2.0 * z0, 0.0) / denom;
            lines.push(format!(
                "{f_ghz} {} {} {} {} {} {} {} {}",
                s11.re, s11.im, s21.re, s21.im, s21.re, s21.im, s11.re, s11.im
            ));
        }
        let net = TouchstoneNetwork::parse_str(&lines.join("\n"), Some(2)).expect("parse s2p");
        assert_eq!(net.num_ports, 2);
        let y_1g = net.eval_y(1.0e9);
        let w1 = 2.0 * std::f64::consts::PI * 1.0e9;
        let want_y = C64::new(1.0, 0.0) / C64::new(r, w1 * l);
        assert!((y_1g[0].0 - want_y.re).abs() < 1e-12);
        assert!((y_1g[0].1 - want_y.im).abs() < 1e-12);
        assert!((y_1g[1].0 + want_y.re).abs() < 1e-12);
        let g_dc = net.dc_conductance_matrix();
        // Exact DC conductance = 1 / 2 Ohm = 0.5 S!
        assert!((g_dc[0] - 0.5).abs() < 1e-9, "g_dc={g_dc:?}");
        assert!((g_dc[1] + 0.5).abs() < 1e-9, "g_dc={g_dc:?}");
    }
}
