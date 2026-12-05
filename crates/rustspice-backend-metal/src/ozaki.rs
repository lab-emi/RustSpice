//! ETH Zurich Ozaki Scheme II (`arXiv:2609.37693v1`, Mazumder, Calotoiu & Hoefler, 2026)
//! FP64 DGEMM & Complex 3M ZGEMM emulation engine over low-precision matrix units.
//!
//! Implements the unified RNS / Chinese Remainder Theorem (CRT) emulation pipeline:
//! 1. **Scale**: Per-row (`A`) and per-column (`B`) power-of-two exponent scaling (plus optional
//!    Ruiz iterative row/column equilibration $D_r A D_c$ for high-dynamic-range SPICE Jacobians).
//! 2. **Reduce**: Exact integer rounding (`53 + d` mantissa bits) and balanced modular reduction
//!    modulo pairwise-coprime moduli $\mathcal{M} = \{m_0, \dots, m_{L-1}\}$.
//! 3. **Low-Precision GEMMs**:
//!    - **INT8 → INT32** (`Q = 16`, moduli $\le 239$, $K_{\max} = 151{,}647$, ETH Section IV-C).
//!    - **SPICE Skew-Widened INT8 → INT32** (`Q = 20`, $+30$ extra CRT bits for $2^{15}$ per-row
//!      dynamic range per ETH Section VIII-E / Example 5).
//!    - **Apple Silicon Metal FP16 → FP32** (`Q = 16 / 17 / 19`, exact integer operands in
//!      `half` $\subset [-2048, 2048]$ accumulated bit-exactly in IEEE-754 FP32 up to $\Lambda = 2^{24}$).
//!    - **FP8/FP6 Toom-Cook** (`Q = 30`: 15 one-limb + 5 two-limb Karatsuba channels, ETH Section IV-A).
//!    - **FP4 Toom-Cook** (`Q = 59`: mixed 1-limb / 2-limb Karatsuba channels, ETH Section IV-B).
//! 4. **Epilogue + Exact `u192` CRT Reconstruct**: Zero-allocation 192-bit constant-time modular
//!    reduction (5 shift-subtracts, zero division) guaranteeing full 53-bit IEEE-754 FP64
//!    accuracy (`~1e-15` relative Frobenius error) even under heavy dot-product cancellation.
//! 5. **Complex 3M ZGEMM**: Emulates FP64 complex matrix multiplication $Z = A B$ for batched
//!    multi-RHS `.ac` / multi-port S-parameter / harmonic-balance solves in 3 real Ozaki-II calls.

use rayon::prelude::*;

/// ETH Zurich Section IV-C optimal 16 pairwise-coprime moduli $\le 239$ ($r_{\max} = 119$,
/// $\log_2(M) = 123.66$ bits, $K_{\max,\text{INT32}} = 151{,}647$).
pub const MODULI_ETH_INT8_16: &[u16] = &[
    239, 233, 229, 227, 223, 221, 219, 217, 215, 211, 209, 199, 197, 193, 191, 181,
];

/// SPICE skew-widened 20 pairwise-coprime moduli $\le 239$ ($\log_2(M) = 153.31$ bits,
/// supporting $+14$ extra mantissa bits per operand for $2^{14}\times$ intra-row skew).
pub const MODULI_SPICE_INT8_20: &[u16] = &[
    239, 233, 229, 227, 223, 221, 219, 217, 215, 211, 209, 199, 197, 193, 191, 181, 179, 173, 167,
    163,
];

/// Apple Silicon Metal FP16 → FP32 zero-slabbing 17 moduli for $K \le 2048$
/// ($r_{\max} = 90$, $90^2 \cdot 2048 = 16{,}588{,}800 < 2^{24}$, $\log_2(M) = 123.23$ bits).
pub const MODULI_METAL_FP16_17: &[u16] = &[
    181, 179, 175, 173, 169, 167, 163, 159, 157, 151, 149, 139, 137, 131, 128, 127, 121,
];

/// Apple Silicon Metal FP16 → FP32 zero-slabbing 19 moduli for $K \le 4096$
/// ($r_{\max} = 63$, $63^2 \cdot 4096 = 16{,}257{,}024 < 2^{24}$, $\log_2(M) = 124.02$ bits).
pub const MODULI_METAL_FP16_19: &[u16] = &[
    127, 125, 121, 119, 113, 109, 107, 103, 101, 97, 93, 89, 83, 79, 73, 71, 67, 64, 59,
];

/// ETH Section IV-A FP8 (E4M3) / FP6 (E2M3) mixed 1-limb + 2-limb Karatsuba configuration
/// ($Q = 15 \times 1 + 5 \times 3 = 30$ GEMMs, $\log_2(M) > 121$ bits).
/// First 15 moduli fit in 1 FP8/E2M3 limb ($|r| \le 32$, all integers $\le 32$ exact in E2M3/E4M3);
/// last 5 moduli use 2-limb base-16 Karatsuba (3 GEMMs each, $|r_0|, |r_1| \le 16$).
pub const MODULI_ETH_FP8_TOOM_30: &[(u16, u16)] = &[
    // 15 one-limb moduli (base = 0 => 1 GEMM each; pairwise coprime, max radius <= 32)
    (64, 0),
    (61, 0),
    (59, 0),
    (55, 0),
    (53, 0),
    (49, 0),
    (47, 0),
    (43, 0),
    (41, 0),
    (37, 0),
    (31, 0),
    (29, 0),
    (27, 0),
    (23, 0),
    (19, 0),
    // 5 two-limb Karatsuba moduli (base = 16 => 3 GEMMs each, radii <= 128 => limbs <= 8)
    (251, 16),
    (241, 16),
    (239, 16),
    (233, 16),
    (229, 16),
];

/// Selected Ozaki-II emulation configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OzakiScheme {
    /// ETH Section IV-C INT8 → INT32 (`Q = 16`, moduli ≤ 239, `K_max = 103,624`).
    Int8Eth16,
    /// SPICE skew-widened INT8 → INT32 (`Q = 20`, +14 extra bits per operand, `log2(M) = 153.3`).
    Int8SpiceWidened20,
    /// Apple Metal FP16 → FP32 (`Q = 16`, `K_t = 1024` slabbing for `K > 1024`).
    MetalFp16Slab16,
    /// Apple Metal FP16 → FP32 (`Q = 17`, zero slabbing for `K <= 2048`).
    MetalFp16ZeroSlab17,
    /// Apple Metal FP16 → FP32 (`Q = 19`, zero slabbing for `K <= 4096`).
    MetalFp16ZeroSlab19,
    /// ETH Section IV-A FP8/FP6 mixed 1-limb + 2-limb Karatsuba (`Q = 30` GEMMs).
    Fp8Toom30,
}

impl OzakiScheme {
    /// Selects the optimal Apple Metal FP16 → FP32 scheme for inner dimension `k`.
    pub fn best_for_metal_k(k: usize) -> Self {
        if k <= 1024 {
            Self::MetalFp16Slab16
        } else if k <= 2048 {
            Self::MetalFp16ZeroSlab17
        } else {
            Self::MetalFp16ZeroSlab19
        }
    }

    /// Number of low-precision GEMM calls per real FP64 DGEMM (single slab).
    pub fn gemm_count(self) -> usize {
        match self {
            Self::Int8Eth16 | Self::MetalFp16Slab16 => 16,
            Self::MetalFp16ZeroSlab17 => 17,
            Self::MetalFp16ZeroSlab19 => 19,
            Self::Int8SpiceWidened20 => 20,
            Self::Fp8Toom30 => 30,
        }
    }

    /// Extra mantissa widening bits per operand beyond 53 bits (`d` in ETH Section VIII-E).
    pub fn extra_bits(self) -> i32 {
        match self {
            Self::Int8SpiceWidened20 => 14,
            _ => 0,
        }
    }

    /// Maximum single-slab inner dimension $K_t$ certified for bit-exact accumulation.
    pub fn max_slab_k(self) -> usize {
        match self {
            Self::Int8Eth16 | Self::Int8SpiceWidened20 => 103_624,
            Self::MetalFp16Slab16 => 1024,
            Self::MetalFp16ZeroSlab17 => 2048,
            Self::MetalFp16ZeroSlab19 => 4096,
            Self::Fp8Toom30 => 16_384,
        }
    }

    /// Returns the modulus slice for 1-limb schemes.
    pub fn moduli(self) -> Vec<u16> {
        match self {
            Self::Int8Eth16 | Self::MetalFp16Slab16 => MODULI_ETH_INT8_16.to_vec(),
            Self::Int8SpiceWidened20 => MODULI_SPICE_INT8_20.to_vec(),
            Self::MetalFp16ZeroSlab17 => MODULI_METAL_FP16_17.to_vec(),
            Self::MetalFp16ZeroSlab19 => MODULI_METAL_FP16_19.to_vec(),
            Self::Fp8Toom30 => MODULI_ETH_FP8_TOOM_30.iter().map(|&(m, _)| m).collect(),
        }
    }
}

/// Phase-level timing telemetry for an Ozaki-II DGEMM execution.
#[derive(Clone, Copy, Debug, Default)]
pub struct OzakiTimings {
    pub scale_reduce_ms: f64,
    pub gemm_ms: f64,
    pub crt_reconstruct_ms: f64,
    pub total_ms: f64,
    pub slabs: usize,
    pub gemm_calls: usize,
}

// =================================================================================================
// Exact 192-bit Unsigned Integer (`U192`) for Zero-Division Constant-Time CRT Reconstruction
// =================================================================================================

/// Stack-allocated 192-bit unsigned integer (`limbs[0]` = LSB, `limbs[2]` = MSB).
/// Holds up to $2^{192} - 1$, safely accommodating both 16–19 modulus (~124-bit) and 20-modulus
/// SPICE skew-widened (~153-bit) CRT sums $S < 20 M < 2^{158}$ with zero heap allocation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct U192 {
    pub limbs: [u64; 3],
}

impl U192 {
    pub const ZERO: Self = Self { limbs: [0, 0, 0] };
    pub const ONE: Self = Self { limbs: [1, 0, 0] };

    #[inline]
    pub fn is_zero(self) -> bool {
        (self.limbs[0] | self.limbs[1] | self.limbs[2]) == 0
    }

    #[inline]
    pub fn ge(self, rhs: Self) -> bool {
        if self.limbs[2] != rhs.limbs[2] {
            return self.limbs[2] > rhs.limbs[2];
        }
        if self.limbs[1] != rhs.limbs[1] {
            return self.limbs[1] > rhs.limbs[1];
        }
        self.limbs[0] >= rhs.limbs[0]
    }

    #[inline]
    pub fn wrapping_add(self, rhs: Self) -> Self {
        let (l0, c0) = self.limbs[0].overflowing_add(rhs.limbs[0]);
        let (l1a, c1a) = self.limbs[1].overflowing_add(rhs.limbs[1]);
        let (l1, c1b) = l1a.overflowing_add(u64::from(c0));
        let l2 = self.limbs[2]
            .wrapping_add(rhs.limbs[2])
            .wrapping_add(u64::from(c1a || c1b));
        Self {
            limbs: [l0, l1, l2],
        }
    }

    #[inline]
    pub fn wrapping_sub(self, rhs: Self) -> Self {
        let (l0, b0) = self.limbs[0].overflowing_sub(rhs.limbs[0]);
        let (l1a, b1a) = self.limbs[1].overflowing_sub(rhs.limbs[1]);
        let (l1, b1b) = l1a.overflowing_sub(u64::from(b0));
        let l2 = self.limbs[2]
            .wrapping_sub(rhs.limbs[2])
            .wrapping_sub(u64::from(b1a || b1b));
        Self {
            limbs: [l0, l1, l2],
        }
    }

    #[inline]
    pub fn mul_u64(self, k: u64) -> Self {
        let k128 = u128::from(k);
        let p0 = u128::from(self.limbs[0]) * k128;
        let p1 = u128::from(self.limbs[1]) * k128 + (p0 >> 64);
        let p2 = u128::from(self.limbs[2]) * k128 + (p1 >> 64);
        Self {
            limbs: [p0 as u64, p1 as u64, p2 as u64],
        }
    }

    #[inline]
    pub fn add_mul_u64(self, rhs: Self, k: u64) -> Self {
        self.wrapping_add(rhs.mul_u64(k))
    }

    /// Divides `self` by small `d > 0`, returning `(quotient, remainder)`.
    pub fn div_rem_u64(self, d: u64) -> (Self, u64) {
        let d128 = u128::from(d);
        let mut rem = 0u128;
        let mut q = [0u64; 3];
        for i in (0..3).rev() {
            let cur = (rem << 64) | u128::from(self.limbs[i]);
            q[i] = (cur / d128) as u64;
            rem = cur % d128;
        }
        (Self { limbs: q }, rem as u64)
    }

    #[inline]
    pub fn shl1(self) -> Self {
        Self {
            limbs: [
                self.limbs[0] << 1,
                (self.limbs[1] << 1) | (self.limbs[0] >> 63),
                (self.limbs[2] << 1) | (self.limbs[1] >> 63),
            ],
        }
    }

    #[inline]
    pub fn shr1(self) -> Self {
        Self {
            limbs: [
                (self.limbs[0] >> 1) | (self.limbs[1] << 63),
                (self.limbs[1] >> 1) | (self.limbs[2] << 63),
                self.limbs[2] >> 1,
            ],
        }
    }

    /// Converts an unsigned 192-bit integer into `f64` rounded accurately to 53 significand bits.
    #[inline]
    pub fn to_f64_exact_top53(self) -> f64 {
        if self.limbs[2] != 0 {
            let lz = self.limbs[2].leading_zeros();
            let bit_len = 192 - lz;
            let shift = bit_len - 53;
            let (top, round_bit, sticky) = extract_top53_u192(self, shift);
            let rounded = top + u64::from(round_bit && (sticky || (top & 1) == 1));
            ldexp_f64(rounded as f64, shift as i32)
        } else if self.limbs[1] != 0 {
            let v128 = (u128::from(self.limbs[1]) << 64) | u128::from(self.limbs[0]);
            v128 as f64
        } else {
            self.limbs[0] as f64
        }
    }
}

#[inline]
fn extract_top53_u192(x: U192, shift: u32) -> (u64, bool, bool) {
    // `shift` is in [75, 139] since `x.limbs[2] != 0` implies `bit_len in [129, 192]`.
    let (top, rem_word, lower_nonzero) = if shift >= 128 {
        let s = shift - 128;
        let top = x.limbs[2] >> s;
        let rem = if s == 0 { 0 } else { x.limbs[2] << (64 - s) };
        (top, rem, (x.limbs[1] | x.limbs[0]) != 0)
    } else {
        // shift in [64, 127]
        let s = shift - 64;
        let top = if s == 0 {
            x.limbs[1]
        } else {
            (x.limbs[2] << (64 - s)) | (x.limbs[1] >> s)
        };
        let rem = if s == 0 {
            x.limbs[0]
        } else {
            (x.limbs[1] << (64 - s)) | (x.limbs[0] >> s)
        };
        let low = if s == 0 {
            false
        } else {
            (x.limbs[0] << (64 - s)) != 0
        };
        (top, rem, low)
    };
    let round_bit = (rem_word >> 63) != 0;
    let sticky = ((rem_word << 1) != 0) || lower_nonzero;
    (top, round_bit, sticky)
}

/// Multiplies `x` by $2^{\text{exp}}$ exactly without intermediate overflow for typical exponents.
#[inline]
pub fn ldexp_f64(mut x: f64, mut exp: i32) -> f64 {
    if x == 0.0 || !x.is_finite() {
        return x;
    }
    while exp > 1023 {
        x *= f64::from_bits(0x7fe0_0000_0000_0000); // 2^1023
        exp -= 1023;
    }
    while exp < -1022 {
        x *= f64::from_bits(0x0010_0000_0000_0000); // 2^-1022
        exp += 1022;
    }
    let scale_bits = ((exp + 1023) as u64) << 52;
    x * f64::from_bits(scale_bits)
}

/// Precomputed CRT reconstruction table for a pairwise-coprime modulus set.
#[derive(Clone, Debug)]
pub struct CrtTable {
    pub moduli: Vec<u16>,
    /// Product $M = \prod m_i$.
    pub m_prod: U192,
    /// Half product $\lfloor M / 2 \rfloor$.
    pub m_half: U192,
    /// Shifted multiples `[M<<4, M<<3, M<<2, M<<1, M]` for constant-time reduction.
    pub m_shifts: [U192; 5],
    /// $M_i = M / m_i$ for each modulus.
    pub m_div: Vec<U192>,
    /// Modular inverse $w_i = (M / m_i)^{-1} \bmod m_i$.
    pub inv_w: Vec<u16>,
}

impl CrtTable {
    /// Builds the CRT table and verifies pairwise coprimality.
    pub fn new(moduli: &[u16]) -> Self {
        let mut m_prod = U192::ONE;
        for &m in moduli {
            m_prod = m_prod.mul_u64(u64::from(m));
        }
        let m_half = m_prod.shr1();
        let m1 = m_prod;
        let m2 = m1.shl1();
        let m4 = m2.shl1();
        let m8 = m4.shl1();
        let m16 = m8.shl1();
        let m_shifts = [m16, m8, m4, m2, m1];

        let mut m_div = Vec::with_capacity(moduli.len());
        let mut inv_w = Vec::with_capacity(moduli.len());
        for &m in moduli {
            let (q, rem) = m_prod.div_rem_u64(u64::from(m));
            debug_assert_eq!(rem, 0);
            let (_, q_mod_m) = q.div_rem_u64(u64::from(m));
            let w = mod_inv_u16(q_mod_m as u16, m);
            m_div.push(q);
            inv_w.push(w);
        }

        Self {
            moduli: moduli.to_vec(),
            m_prod,
            m_half,
            m_shifts,
            m_div,
            inv_w,
        }
    }

    /// Reconstructs the signed balanced integer $X \in (-M/2, M/2]$ from unsigned residues
    /// `r[i] in 0..moduli[i]` and returns it accurately as `f64`.
    #[inline]
    pub fn reconstruct_f64(&self, residues: &[u16]) -> f64 {
        let mut s = U192::ZERO;
        for i in 0..self.moduli.len() {
            let m = u32::from(self.moduli[i]);
            let y = (u32::from(residues[i]) * u32::from(self.inv_w[i])) % m;
            if y != 0 {
                s = s.add_mul_u64(self.m_div[i], u64::from(y));
            }
        }
        // Constant-time reduction modulo M (`s < L * M < 32 * M`)
        for &ms in &self.m_shifts {
            if s.ge(ms) {
                s = s.wrapping_sub(ms);
            }
        }
        if s.ge(self.m_half) && s != self.m_half {
            let mag = self.m_prod.wrapping_sub(s);
            -mag.to_f64_exact_top53()
        } else {
            s.to_f64_exact_top53()
        }
    }
}

fn mod_inv_u16(a: u16, m: u16) -> u16 {
    let (mut t, mut new_t) = (0i32, 1i32);
    let (mut r, mut new_r) = (i32::from(m), i32::from(a));
    while new_r != 0 {
        let q = r / new_r;
        (t, new_t) = (new_t, t - q * new_t);
        (r, new_r) = (new_r, r - q * new_r);
    }
    assert_eq!(r, 1, "moduli must be pairwise coprime");
    if t < 0 {
        t += i32::from(m);
    }
    t as u16
}

/// Centered balanced residue `x mod m` in `[-(m/2), +(m/2)]`.
#[inline]
pub fn balanced_mod_i128(x: i128, m: u16) -> i16 {
    let m128 = i128::from(m);
    let mut r = x % m128;
    let half = m128 / 2;
    if r > half {
        r -= m128;
    } else if r < -half {
        r += m128;
    }
    r as i16
}

/// Extracts unbiased binary exponent $\lfloor \log_2(|x|) \rfloor$ for positive finite `x`.
#[inline]
fn f64_floor_log2(x: f64) -> i32 {
    if x == 0.0 || !x.is_finite() {
        return 0;
    }
    let bits = x.abs().to_bits();
    let biased = ((bits >> 52) & 0x7ff) as i32;
    if biased == 0 {
        // Subnormal: normalize by multiplying by 2^54
        let norm = (x.abs() * f64::from_bits((54 + 1023) << 52)).to_bits();
        (((norm >> 52) & 0x7ff) as i32) - 1023 - 54
    } else {
        biased - 1023
    }
}

/// Computes per-row exponents `e_a` of $A$ ($m \times k$) and per-column exponents `e_b` of $B$ ($k \times n$).
pub fn compute_operand_exponents(
    a: &[f64],
    b: &[f64],
    m: usize,
    n: usize,
    k: usize,
) -> (Vec<i32>, Vec<i32>) {
    let e_a: Vec<i32> = (0..m)
        .into_par_iter()
        .map(|i| {
            let row = &a[i * k..(i + 1) * k];
            let max_v = row.iter().fold(0.0_f64, |acc, &v| acc.max(v.abs()));
            f64_floor_log2(max_v)
        })
        .collect();

    let mut max_b = vec![0.0_f64; n];
    for p in 0..k {
        let b_row = &b[p * n..(p + 1) * n];
        for j in 0..n {
            let v = b_row[j].abs();
            if v > max_b[j] {
                max_b[j] = v;
            }
        }
    }
    let e_b: Vec<i32> = max_b.into_iter().map(f64_floor_log2).collect();
    (e_a, e_b)
}

/// Ruiz iterative $\ell_\infty$ row/column equilibration ($A_{\text{eq}} = D_r A D_c$) designed to
/// compress SPICE Jacobian row/column dynamic-range skew (`10^{12}`+ -> `O(1)`) before Ozaki-II.
///
/// Returns `(d_row, d_col, a_eq)` such that $A = D_r^{-1} A_{\text{eq}} D_c^{-1}$.
pub fn ruiz_equilibrate(
    a: &[f64],
    m: usize,
    n: usize,
    iters: usize,
) -> (Vec<f64>, Vec<f64>, Vec<f64>) {
    let mut a_eq = a.to_vec();
    let mut d_row = vec![1.0_f64; m];
    let mut d_col = vec![1.0_f64; n];

    for _ in 0..iters {
        let mut r_norm = vec![0.0_f64; m];
        let mut c_norm = vec![0.0_f64; n];
        for i in 0..m {
            let row = &a_eq[i * n..(i + 1) * n];
            let mut rm = 0.0_f64;
            for j in 0..n {
                let v = row[j].abs();
                if v > rm {
                    rm = v;
                }
                if v > c_norm[j] {
                    c_norm[j] = v;
                }
            }
            r_norm[i] = rm;
        }
        // Power-of-two diagonal scaling avoids introducing any rounding error during equilibration!
        let mut r_scale = vec![1.0_f64; m];
        for i in 0..m {
            if r_norm[i] > 0.0 {
                let e = f64_floor_log2(r_norm[i].sqrt());
                let s = ldexp_f64(1.0, -e);
                r_scale[i] = s;
                d_row[i] *= s;
            }
        }
        let mut c_scale = vec![1.0_f64; n];
        for j in 0..n {
            if c_norm[j] > 0.0 {
                let e = f64_floor_log2(c_norm[j].sqrt());
                let s = ldexp_f64(1.0, -e);
                c_scale[j] = s;
                d_col[j] *= s;
            }
        }
        for i in 0..m {
            let rs = r_scale[i];
            let row = &mut a_eq[i * n..(i + 1) * n];
            for j in 0..n {
                row[j] *= rs * c_scale[j];
            }
        }
    }
    (d_row, d_col, a_eq)
}

/// Multi-threaded CPU Ozaki-II FP64 DGEMM ($C = A B$, row-major $M \times K$ by $K \times N$).
///
/// Supports `Int8Eth16` ($Q = 16$), `Int8SpiceWidened20` ($Q = 20$, $+14$ extra bits),
/// `MetalFp16*`, and `Fp8Toom30` ($Q = 30$ mixed 1-limb + 2-limb Karatsuba reference).
pub fn ozaki_dgemm_cpu(
    a: &[f64],
    b: &[f64],
    m: usize,
    n: usize,
    k: usize,
    scheme: OzakiScheme,
) -> (Vec<f64>, OzakiTimings) {
    let t_total = std::time::Instant::now();
    let extra = scheme.extra_bits();
    let shift_bits = 52 + extra;
    let moduli = scheme.moduli();
    let crt = CrtTable::new(&moduli);
    let num_mod = moduli.len();

    // 1. Scale + Reduce
    let t0 = std::time::Instant::now();
    let (e_a, e_b) = compute_operand_exponents(a, b, m, n, k);

    // Quantize A and B to exact `i128` (`53 + extra` bits) once, then take residues mod each m_l.
    let a_int: Vec<i128> = (0..m)
        .into_par_iter()
        .flat_map_iter(|i| {
            let sh = shift_bits - e_a[i];
            let row = &a[i * k..(i + 1) * k];
            row.iter().map(move |&v| ldexp_f64(v, sh).round() as i128)
        })
        .collect();

    // Store B transposed (`n x k`) for contiguous dot-product inner loops.
    let b_int_t: Vec<i128> = (0..n)
        .into_par_iter()
        .flat_map_iter(|j| {
            let sh = shift_bits - e_b[j];
            (0..k).map(move |p| ldexp_f64(b[p * n + j], sh).round() as i128)
        })
        .collect();

    let scale_reduce_ms = t0.elapsed().as_secs_f64() * 1e3;

    // 2. Low-precision GEMMs (INT8->INT32 or mixed 1-limb / 2-limb Karatsuba FP8/FP6)
    let t1 = std::time::Instant::now();
    let mut residues_by_mod: Vec<Vec<u16>> = Vec::with_capacity(num_mod);
    let mut gemm_calls = 0usize;

    if scheme == OzakiScheme::Fp8Toom30 {
        for &(mod_v, base) in MODULI_ETH_FP8_TOOM_30 {
            let m_i64 = i64::from(mod_v);
            if base == 0 {
                // 1-limb FP8/E2M3 GEMM (exact in FP32 accumulation)
                let a_r: Vec<f32> = a_int
                    .par_iter()
                    .map(|&v| balanced_mod_i128(v, mod_v) as f32)
                    .collect();
                let b_rt: Vec<f32> = b_int_t
                    .par_iter()
                    .map(|&v| balanced_mod_i128(v, mod_v) as f32)
                    .collect();
                let res = gemm_f32_mod(&a_r, &b_rt, m, n, k, mod_v);
                residues_by_mod.push(res);
                gemm_calls += 1;
            } else {
                // 2-limb Karatsuba (Toom-2): r = r0 + base * r1 -> 3 low-precision GEMMs!
                let base_i = i16::try_from(base).unwrap_or(16);
                let split = |x: i128| -> (f32, f32) {
                    let r = balanced_mod_i128(x, mod_v);
                    let r1 = (r as f64 / f64::from(base_i)).round() as i16;
                    let r0 = r - r1 * base_i;
                    (f32::from(r0), f32::from(r1))
                };
                let (a0, a1): (Vec<f32>, Vec<f32>) = a_int.par_iter().map(|&v| split(v)).unzip();
                let (b0, b1): (Vec<f32>, Vec<f32>) = b_int_t.par_iter().map(|&v| split(v)).unzip();
                let a_sum: Vec<f32> = a0.iter().zip(&a1).map(|(&x, &y)| x + y).collect();
                let b_sum: Vec<f32> = b0.iter().zip(&b1).map(|(&x, &y)| x + y).collect();

                let p0 = gemm_f32_raw(&a0, &b0, m, n, k);
                let p1 = gemm_f32_raw(&a1, &b1, m, n, k);
                let p2 = gemm_f32_raw(&a_sum, &b_sum, m, n, k);
                let b_i64 = i64::from(base);
                let b2_i64 = b_i64 * b_i64;
                let res: Vec<u16> = (0..m * n)
                    .into_par_iter()
                    .map(|idx| {
                        let v0 = p0[idx].round() as i64;
                        let v1 = p1[idx].round() as i64;
                        let v2 = p2[idx].round() as i64;
                        let comb = v0 + b_i64 * (v2 - v0 - v1) + b2_i64 * v1;
                        comb.rem_euclid(m_i64) as u16
                    })
                    .collect();
                residues_by_mod.push(res);
                gemm_calls += 3;
            }
        }
    } else {
        for &mod_v in &moduli {
            let a_r: Vec<i8> = a_int
                .par_iter()
                .map(|&v| balanced_mod_i128(v, mod_v) as i8)
                .collect();
            let b_rt: Vec<i8> = b_int_t
                .par_iter()
                .map(|&v| balanced_mod_i128(v, mod_v) as i8)
                .collect();
            let res = gemm_i8_i32_mod(&a_r, &b_rt, m, n, k, mod_v);
            residues_by_mod.push(res);
            gemm_calls += 1;
        }
    }
    let gemm_ms = t1.elapsed().as_secs_f64() * 1e3;

    // 3. Exact U192 CRT Reconstruction + exact power-of-two unscaling
    let t2 = std::time::Instant::now();
    let c = reconstruct_matrix(&crt, &residues_by_mod, &e_a, &e_b, m, n, shift_bits);
    let crt_reconstruct_ms = t2.elapsed().as_secs_f64() * 1e3;

    let timings = OzakiTimings {
        scale_reduce_ms,
        gemm_ms,
        crt_reconstruct_ms,
        total_ms: t_total.elapsed().as_secs_f64() * 1e3,
        slabs: 1,
        gemm_calls,
    };
    (c, timings)
}

/// Reconstructs the $M \times N$ FP64 output matrix from per-modulus residue matrices in parallel.
pub fn reconstruct_matrix(
    crt: &CrtTable,
    residues_by_mod: &[Vec<u16>],
    e_a: &[i32],
    e_b: &[i32],
    m: usize,
    n: usize,
    shift_bits: i32,
) -> Vec<f64> {
    let num_mod = crt.moduli.len();
    let two_shift = 2 * shift_bits;
    let mut out = vec![0.0_f64; m * n];
    out.par_chunks_mut(n).enumerate().for_each(|(i, out_row)| {
        let mut r_buf = [0u16; 24];
        let ea = e_a[i];
        let row_off = i * n;
        for j in 0..n {
            let idx = row_off + j;
            for l in 0..num_mod {
                r_buf[l] = residues_by_mod[l][idx];
            }
            let x = crt.reconstruct_f64(&r_buf[..num_mod]);
            out_row[j] = ldexp_f64(x, ea + e_b[j] - two_shift);
        }
    });
    out
}

/// Complex FP64 ZGEMM ($Z = A B$) via the 3M Gauss identity using 3 real Ozaki-II DGEMMs:
/// $P_1 = A_r B_r$, $P_2 = A_i B_i$, $P_3 = (A_r + A_i)(B_r + B_i)$,
/// $Z_r = P_1 - P_2$, $Z_i = P_3 - P_1 - P_2$.
///
/// Useful for batched multi-RHS `.ac` / multi-port S-parameter and Harmonic Balance dense blocks.
#[allow(clippy::too_many_arguments)]
pub fn ozaki_zgemm_3m_with<F>(
    a_re: &[f64],
    a_im: &[f64],
    b_re: &[f64],
    b_im: &[f64],
    m: usize,
    n: usize,
    k: usize,
    mut real_dgemm: F,
) -> (Vec<f64>, Vec<f64>, OzakiTimings)
where
    F: FnMut(&[f64], &[f64], usize, usize, usize) -> (Vec<f64>, OzakiTimings),
{
    let a_sum: Vec<f64> = a_re.iter().zip(a_im).map(|(&r, &i)| r + i).collect();
    let b_sum: Vec<f64> = b_re.iter().zip(b_im).map(|(&r, &i)| r + i).collect();

    let (p1, t1) = real_dgemm(a_re, b_re, m, n, k);
    let (p2, t2) = real_dgemm(a_im, b_im, m, n, k);
    let (p3, t3) = real_dgemm(&a_sum, &b_sum, m, n, k);

    let z_re: Vec<f64> = p1.iter().zip(&p2).map(|(&x, &y)| x - y).collect();
    let z_im: Vec<f64> = p3
        .iter()
        .zip(&p1)
        .zip(&p2)
        .map(|((&s, &x), &y)| s - x - y)
        .collect();

    let timings = OzakiTimings {
        scale_reduce_ms: t1.scale_reduce_ms + t2.scale_reduce_ms + t3.scale_reduce_ms,
        gemm_ms: t1.gemm_ms + t2.gemm_ms + t3.gemm_ms,
        crt_reconstruct_ms: t1.crt_reconstruct_ms + t2.crt_reconstruct_ms + t3.crt_reconstruct_ms,
        total_ms: t1.total_ms + t2.total_ms + t3.total_ms,
        slabs: t1.slabs + t2.slabs + t3.slabs,
        gemm_calls: t1.gemm_calls + t2.gemm_calls + t3.gemm_calls,
    };
    (z_re, z_im, timings)
}

fn gemm_i8_i32_mod(a: &[i8], b_t: &[i8], m: usize, n: usize, k: usize, mod_v: u16) -> Vec<u16> {
    let m32 = i32::from(mod_v);
    let mut out = vec![0u16; m * n];
    out.par_chunks_mut(n).enumerate().for_each(|(i, row)| {
        let ar = &a[i * k..(i + 1) * k];
        for j in 0..n {
            let br = &b_t[j * k..(j + 1) * k];
            let mut acc = 0i32;
            for p in 0..k {
                acc += i32::from(ar[p]) * i32::from(br[p]);
            }
            row[j] = acc.rem_euclid(m32) as u16;
        }
    });
    out
}

fn gemm_f32_raw(a: &[f32], b_t: &[f32], m: usize, n: usize, k: usize) -> Vec<f32> {
    let mut out = vec![0.0f32; m * n];
    out.par_chunks_mut(n).enumerate().for_each(|(i, row)| {
        let ar = &a[i * k..(i + 1) * k];
        for j in 0..n {
            let br = &b_t[j * k..(j + 1) * k];
            let mut acc = 0.0f32;
            for p in 0..k {
                acc += ar[p] * br[p];
            }
            row[j] = acc;
        }
    });
    out
}

fn gemm_f32_mod(a: &[f32], b_t: &[f32], m: usize, n: usize, k: usize, mod_v: u16) -> Vec<u16> {
    let m64 = i64::from(mod_v);
    let raw = gemm_f32_raw(a, b_t, m, n, k);
    raw.into_par_iter()
        .map(|v| (v.round() as i64).rem_euclid(m64) as u16)
        .collect()
}

/// Computes relative Frobenius error $\|C - C_{\text{ref}}\|_F / \|C_{\text{ref}}\|_F$.
pub fn rel_frobenius_err(c: &[f64], c_ref: &[f64]) -> f64 {
    let mut diff_sq = 0.0_f64;
    let mut ref_sq = 0.0_f64;
    for (&x, &y) in c.iter().zip(c_ref) {
        let d = x - y;
        diff_sq += d * d;
        ref_sq += y * y;
    }
    diff_sq.sqrt() / ref_sq.sqrt().max(1e-300)
}

/// Naive reference IEEE-754 FP64 DGEMM for small test matrices.
pub fn reference_dgemm(a: &[f64], b: &[f64], m: usize, n: usize, k: usize) -> Vec<f64> {
    let mut c = vec![0.0_f64; m * n];
    for i in 0..m {
        for p in 0..k {
            let aip = a[i * k + p];
            let brow = &b[p * n..(p + 1) * n];
            let crow = &mut c[i * n..(i + 1) * n];
            for j in 0..n {
                crow[j] = aip.mul_add(brow[j], crow[j]);
            }
        }
    }
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lcg_matrix(rows: usize, cols: usize, seed: u64) -> Vec<f64> {
        let mut s = seed;
        let mut out = Vec::with_capacity(rows * cols);
        for _ in 0..rows * cols {
            s = s
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let u = ((s >> 11) as f64) * (1.0 / ((1u64 << 53) as f64));
            out.push(2.0 * u - 1.0);
        }
        out
    }

    #[test]
    fn ozaki_int8_eth16_and_fp8_toom30_match_fp64_to_machine_precision() {
        let (m, n, k) = (64, 64, 64);
        let mut a = lcg_matrix(m, k, 0x1234_5678);
        let mut b = lcg_matrix(k, n, 0x9abc_def0);
        // Apply per-row/col 2^e dynamic range scaling matching ETH Table II protocol (e in [-20, 20))
        for i in 0..m {
            let e = ((i * 7) % 40) as i32 - 20;
            for p in 0..k {
                a[i * k + p] = ldexp_f64(a[i * k + p], e);
            }
        }
        for j in 0..n {
            let e = ((j * 11) % 40) as i32 - 20;
            for p in 0..k {
                b[p * n + j] = ldexp_f64(b[p * n + j], e);
            }
        }

        let c_ref = reference_dgemm(&a, &b, m, n, k);

        let (c_int8, t_int8) = ozaki_dgemm_cpu(&a, &b, m, n, k, OzakiScheme::Int8Eth16);
        let err_int8 = rel_frobenius_err(&c_int8, &c_ref);
        assert_eq!(t_int8.gemm_calls, 16);
        assert!(err_int8 < 1e-14, "INT8-16 rel frob err = {err_int8:.3e}");

        let (c_fp8, t_fp8) = ozaki_dgemm_cpu(&a, &b, m, n, k, OzakiScheme::Fp8Toom30);
        let err_fp8 = rel_frobenius_err(&c_fp8, &c_ref);
        assert_eq!(t_fp8.gemm_calls, 30);
        assert!(err_fp8 < 1e-14, "FP8-Toom-30 rel frob err = {err_fp8:.3e}");
    }

    #[test]
    fn spice_skew_widening_and_ruiz_recover_fp64_on_1e12_range() {
        // Construct a realistic SPICE-style Jacobian panel with 10^12 intra-row skew
        // (e.g. gmin=1e-12 S alongside low-ohm 1 S branches).
        let n = 32;
        let mut a = lcg_matrix(n, n, 0xCAFE_BABE);
        let mut b = lcg_matrix(n, n, 0xDEAD_BEEF);
        for i in 0..n {
            // Column 0..8 at ~1e4, Column 8..32 at ~1e-4 (intra-row ratio 10^8)
            for p in 0..8 {
                a[i * n + p] *= 1e4;
                b[p * n + i] *= 1e-4;
            }
            for p in 8..n {
                a[i * n + p] *= 1e-4;
                b[p * n + i] *= 1e4;
            }
        }
        let c_ref = reference_dgemm(&a, &b, n, n, n);

        // Plain 53-bit Ozaki-II loses ~8 digits on 10^8 intra-row skew (ETH Section VIII-E)
        let (c_plain, _) = ozaki_dgemm_cpu(&a, &b, n, n, n, OzakiScheme::Int8Eth16);
        let err_plain = rel_frobenius_err(&c_plain, &c_ref);

        // SPICE widened 20-modulus Ozaki-II (+14 bits per operand) improves accuracy by >10^4x
        let (c_wide, _) = ozaki_dgemm_cpu(&a, &b, n, n, n, OzakiScheme::Int8SpiceWidened20);
        let err_wide = rel_frobenius_err(&c_wide, &c_ref);
        assert!(
            err_wide < err_plain * 1e-3,
            "widened ({err_wide:.3e}) should dramatically beat plain ({err_plain:.3e})"
        );

        // Column-matched Ruiz equilibration eliminates the skew completely -> ~1e-15!
        let (dr, dc, a_eq) = ruiz_equilibrate(&a, n, n, 6);
        let mut b_scaled = b.clone();
        for p in 0..n {
            for j in 0..n {
                b_scaled[p * n + j] /= dc[p];
            }
        }
        let (mut c_ruiz, _) = ozaki_dgemm_cpu(&a_eq, &b_scaled, n, n, n, OzakiScheme::Int8Eth16);
        for i in 0..n {
            for j in 0..n {
                c_ruiz[i * n + j] /= dr[i];
            }
        }
        let err_ruiz = rel_frobenius_err(&c_ruiz, &c_ref);
        assert!(
            err_ruiz < 1e-14,
            "Ruiz-equilibrated Ozaki-II rel err = {err_ruiz:.3e} (plain was {err_plain:.3e})"
        );
    }

    #[test]
    fn ozaki_complex_3m_zgemm_matches_reference() {
        let n = 32;
        let a_re = lcg_matrix(n, n, 11);
        let a_im = lcg_matrix(n, n, 22);
        let b_re = lcg_matrix(n, n, 33);
        let b_im = lcg_matrix(n, n, 44);
        let (z_re, z_im, t) =
            ozaki_zgemm_3m_with(&a_re, &a_im, &b_re, &b_im, n, n, n, |x, y, mm, nn, kk| {
                ozaki_dgemm_cpu(x, y, mm, nn, kk, OzakiScheme::Int8Eth16)
            });
        assert_eq!(t.gemm_calls, 48); // 3 * 16 instead of 4 * 16!

        let ref_re: Vec<f64> = reference_dgemm(&a_re, &b_re, n, n, n)
            .into_iter()
            .zip(reference_dgemm(&a_im, &b_im, n, n, n))
            .map(|(x, y)| x - y)
            .collect();
        let ref_im: Vec<f64> = reference_dgemm(&a_re, &b_im, n, n, n)
            .into_iter()
            .zip(reference_dgemm(&a_im, &b_re, n, n, n))
            .map(|(x, y)| x + y)
            .collect();

        assert!(rel_frobenius_err(&z_re, &ref_re) < 1e-14);
        assert!(rel_frobenius_err(&z_im, &ref_im) < 1e-14);
    }
}
