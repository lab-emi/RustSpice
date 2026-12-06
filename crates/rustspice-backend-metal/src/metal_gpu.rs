//! Native Apple Silicon Metal GPU executor for ETH Zurich Ozaki-II FP64 DGEMM emulation.
//!
//! Runs directly on Apple Silicon hardware (`Metal.framework` + `MetalPerformanceShaders.framework`)
//! over `MTLResourceStorageModeShared` Unified Memory Architecture (UMA) zero-copy buffers:
//! 1. **Scale**: Fast CPU/rayon pass computes row/column exponents `(e_a, e_b)` and writes
//!    exact 53-bit signed `i64` integer operands directly into UMA shared buffers.
//! 2. **GPU Reduce (`ozaki_reduce_i64_to_f16`)**: Metal compute shader reduces `i64` operands
//!    modulo all $L$ coprime moduli into $L$ `half` (`FP16`) residue planes (every integer in
//!    $[-119, 119] \subset [-2048, 2048]$ is bit-exact in IEEE-754 `half`).
//! 3. **GPU Matrix Units (`MPSMatrixMultiplication`, `FP16 -> FP32`)**: Dispatches all $L$
//!    matrix multiplications (with automatic $K_t$ slabbing when $K > K_{\max}$) on Apple
//!    Silicon's dedicated `simdgroup_matrix` / Neural Accelerator FP16→FP32 matrix hardware
//!    (bit-exact integer accumulation up to $\Lambda = 2^{24}$).
//! 4. **GPU Epilogue (`ozaki_epilogue_mod_acc`)**: Reduces each `float` output tile modulo $m_\ell$
//!    and accumulates across slabs into `ushort` residue planes.
//! 5. **GPU Exact `U192` CRT Reconstruct (`ozaki_crt_u192_to_f64bits`)**: Performs exact 192-bit
//!    unsigned integer CRT reconstruction in native Metal `ulong` registers, packs the exact
//!    64-bit IEEE-754 `f64` bit pattern (`sign | exp | mantissa52`) as `ulong` directly on the
//!    GPU (despite MSL lacking a `double` type!), and writes straight into the UMA output slice.

#![cfg(target_os = "macos")]

use std::ffi::{c_char, c_void, CStr, CString};
use std::ptr;
use std::time::Instant;

use rayon::prelude::*;

use crate::ozaki::{compute_operand_exponents, ldexp_f64, CrtTable, OzakiScheme, OzakiTimings};

type Id = *mut c_void;
type Sel = *mut c_void;

const MTL_RESOURCE_STORAGE_MODE_SHARED: usize = 0;
const MPS_DATA_TYPE_FLOAT16: u32 = 0x1000_0010;
const MPS_DATA_TYPE_FLOAT32: u32 = 0x1000_0020;

#[repr(C)]
#[derive(Clone, Copy)]
struct MtlSize {
    width: usize,
    height: usize,
    depth: usize,
}

/// GPU-side precomputed CRT constants passed in a constant buffer (matches MSL `CrtParams`).
#[repr(C)]
#[derive(Clone, Copy)]
struct GpuCrtParams {
    num_mod: u32,
    m_rows: u32,
    n_cols: u32,
    two_shift: i32,
    m_prod: [u64; 3],
    _pad0: u64,
    m_half: [u64; 3],
    _pad1: u64,
    m_shifts: [[u64; 4]; 5], // 3 limbs + 1 pad for 16-byte Metal alignment
    m_div: [[u64; 4]; 24],
    moduli: [u32; 24],
    inv_w: [u32; 24],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ReduceAllParams {
    rows: u32,
    cols: u32,
    src_stride: u32,
    src_col_off: u32,
    src_row_off: u32,
    plane_stride: u32,
    num_mod: u32,
    _pad: u32,
    moduli: [u32; 24],
    inv_m: [u32; 24],
    p20: [u32; 24],
    p40: [u32; 24],
}

impl ReduceAllParams {
    #[allow(clippy::too_many_arguments)]
    fn new(
        rows: usize,
        cols: usize,
        src_stride: usize,
        src_col_off: usize,
        src_row_off: usize,
        plane_stride: usize,
        moduli: &[u16],
    ) -> Self {
        let mut p = Self {
            rows: rows as u32,
            cols: cols as u32,
            src_stride: src_stride as u32,
            src_col_off: src_col_off as u32,
            src_row_off: src_row_off as u32,
            plane_stride: plane_stride as u32,
            num_mod: moduli.len() as u32,
            _pad: 0,
            moduli: [1; 24],
            inv_m: [0; 24],
            p20: [0; 24],
            p40: [0; 24],
        };
        for (i, &m_u16) in moduli.iter().enumerate() {
            let m = u64::from(m_u16);
            p.moduli[i] = m as u32;
            p.inv_m[i] = ((1u64 << 32) / m) as u32;
            p.p20[i] = ((1u64 << 20) % m) as u32;
            p.p40[i] = ((1u64 << 40) % m) as u32;
        }
        p
    }
}

#[link(name = "objc")]
extern "C" {
    fn objc_getClass(name: *const c_char) -> Id;
    fn sel_registerName(name: *const c_char) -> Sel;
    fn objc_msgSend();
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
}

#[link(name = "Metal", kind = "framework")]
extern "C" {
    fn MTLCreateSystemDefaultDevice() -> Id;
}

#[inline]
unsafe fn sel(name: &'static [u8]) -> Sel {
    // SAFETY: callers pass NUL-terminated ASCII selector strings.
    unsafe { sel_registerName(name.as_ptr() as *const c_char) }
}

#[inline]
unsafe fn cls(name: &'static [u8]) -> Id {
    // SAFETY: callers pass NUL-terminated ASCII class names.
    unsafe { objc_getClass(name.as_ptr() as *const c_char) }
}

#[inline]
unsafe fn msg_id(obj: Id, s: Sel) -> Id {
    let f: unsafe extern "C" fn(Id, Sel) -> Id = std::mem::transmute(objc_msgSend as *const ());
    unsafe { f(obj, s) }
}

#[inline]
unsafe fn msg_void(obj: Id, s: Sel) {
    let f: unsafe extern "C" fn(Id, Sel) = std::mem::transmute(objc_msgSend as *const ());
    unsafe { f(obj, s) }
}

#[inline]
unsafe fn msg_release(obj: Id) {
    if !obj.is_null() {
        unsafe { msg_void(obj, sel(b"release\0")) };
    }
}

#[inline]
unsafe fn nsstring(text: &str) -> Id {
    let c = CString::new(text).expect("valid CString for NSString");
    let ns_cls = unsafe { cls(b"NSString\0") };
    let f: unsafe extern "C" fn(Id, Sel, *const c_char) -> Id =
        std::mem::transmute(objc_msgSend as *const ());
    unsafe { f(ns_cls, sel(b"stringWithUTF8String:\0"), c.as_ptr()) }
}

struct AutoreleasePool(*mut c_void);
impl AutoreleasePool {
    fn new() -> Self {
        // SAFETY: paired with `objc_autoreleasePoolPop` in `Drop`.
        Self(unsafe { objc_autoreleasePoolPush() })
    }
}
impl Drop for AutoreleasePool {
    fn drop(&mut self) {
        // SAFETY: `self.0` was created by `objc_autoreleasePoolPush`.
        unsafe { objc_autoreleasePoolPop(self.0) };
    }
}

/// Owned `MTLBuffer` wrapper with automatic Objective-C `release` on drop.
struct MtlBuffer {
    raw: Id,
    len_bytes: usize,
}

impl MtlBuffer {
    fn new_shared(device: Id, len_bytes: usize) -> Result<Self, String> {
        let len = len_bytes.max(16);
        let f: unsafe extern "C" fn(Id, Sel, usize, usize) -> Id =
            // SAFETY: exact ARM64 objc_msgSend signature for `newBufferWithLength:options:`.
            unsafe { std::mem::transmute(objc_msgSend as *const ()) };
        let raw = unsafe {
            f(
                device,
                sel(b"newBufferWithLength:options:\0"),
                len,
                MTL_RESOURCE_STORAGE_MODE_SHARED,
            )
        };
        if raw.is_null() {
            return Err(format!(
                "Metal failed to allocate {len} B shared UMA buffer"
            ));
        }
        Ok(Self {
            raw,
            len_bytes: len,
        })
    }

    fn contents_ptr(&self) -> *mut c_void {
        // SAFETY: `self.raw` is a valid shared `MTLBuffer`.
        unsafe { msg_id(self.raw, sel(b"contents\0")) }
    }

    unsafe fn as_slice_mut<T>(&mut self, count: usize) -> &mut [T] {
        debug_assert!(count * std::mem::size_of::<T>() <= self.len_bytes);
        // SAFETY: caller guarantees `T` alignment and bounds within `self.len_bytes`.
        unsafe { std::slice::from_raw_parts_mut(self.contents_ptr() as *mut T, count) }
    }

    unsafe fn as_slice<T>(&self, count: usize) -> &[T] {
        debug_assert!(count * std::mem::size_of::<T>() <= self.len_bytes);
        // SAFETY: caller guarantees `T` alignment and bounds within `self.len_bytes`.
        unsafe { std::slice::from_raw_parts(self.contents_ptr() as *const T, count) }
    }
}

impl Drop for MtlBuffer {
    fn drop(&mut self) {
        // SAFETY: `self.raw` is an owned Objective-C object from `newBufferWithLength:options:`.
        unsafe { msg_release(self.raw) };
    }
}

/// Metal Shading Language kernels for GPU-resident Ozaki-II Reduce, Epilogue, and U192→FP64 CRT.
const OZAKI_MSL_SOURCE: &str = r#"
#include <metal_stdlib>
using namespace metal;

struct ReduceAllParams {
    uint rows;
    uint cols;
    uint src_stride;
    uint src_col_off;
    uint src_row_off;
    uint plane_stride;
    uint num_mod;
    uint _pad;
    uint moduli[24];
    uint inv_m[24];
    uint p20[24];
    uint p40[24];
};

// 1. Fused multi-modulus Barrett reduction: reads each 53-bit signed `long` ONCE and writes
// all `num_mod` FP16 balanced residue planes with zero integer division instructions.
kernel void ozaki_reduce_slab_to_f16(
    device const long*        src [[buffer(0)]],
    device half*              dst [[buffer(1)]],
    constant ReduceAllParams& rp  [[buffer(2)]],
    uint2 gid                     [[thread_position_in_grid]]
) {
    uint c = gid.x;
    uint r = gid.y;
    if (r >= rp.rows || c >= rp.cols) return;
    long x = src[(rp.src_row_off + r) * rp.src_stride + (rp.src_col_off + c)];
    bool neg = x < 0;
    ulong ux = neg ? (ulong)(-x) : (ulong)x;
    uint lo  = (uint)(ux & 0xFFFFFul);
    uint mid = (uint)((ux >> 20) & 0xFFFFFul);
    uint hi  = (uint)(ux >> 40);
    uint out_idx = r * rp.cols + c;
    for (uint l = 0; l < rp.num_mod; ++l) {
        uint m = rp.moduli[l];
        uint sum = lo + mid * rp.p20[l] + hi * rp.p40[l];
        uint q = (uint)(((ulong)sum * (ulong)rp.inv_m[l]) >> 32);
        uint rem = sum - q * m;
        if (rem >= m) rem -= m;
        int srem = neg ? -(int)rem : (int)rem;
        int hm = (int)(m >> 1);
        if (srem > hm) srem -= (int)m;
        else if (srem < -hm) srem += (int)m;
        dst[l * rp.plane_stride + out_idx] = (half)srem;
    }
}

// 2. Division-free Barrett epilogue: reduces exact FP32 slab product modulo `m` and accumulates
// into `ushort` residue plane.
kernel void ozaki_epilogue_mod_acc(
    device const float* gemm_out [[buffer(0)]],
    device ushort* res_acc       [[buffer(1)]],
    constant uint& count         [[buffer(2)]],
    constant uint& mod_v         [[buffer(3)]],
    constant uint& inv_m         [[buffer(4)]],
    constant uint& first_slab    [[buffer(5)]],
    uint gid                     [[thread_position_in_grid]]
) {
    if (gid >= count) return;
    int val = (int)rint(gemm_out[gid]);
    uint u = (uint)(val < 0 ? -val : val);
    uint q = (uint)(((ulong)u * (ulong)inv_m) >> 32);
    uint r = u - q * mod_v;
    if (r >= mod_v) r -= mod_v;
    if (val < 0 && r != 0) r = mod_v - r;
    if (first_slab != 0) {
        res_acc[gid] = (ushort)r;
    } else {
        uint sum = (uint)res_acc[gid] + r;
        if (sum >= mod_v) sum -= mod_v;
        res_acc[gid] = (ushort)sum;
    }
}

struct CrtParams {
    uint num_mod;
    uint m_rows;
    uint n_cols;
    int two_shift;
    ulong m_prod[3];
    ulong _pad0;
    ulong m_half[3];
    ulong _pad1;
    ulong m_shifts[20]; // 5 * 4
    ulong m_div[96];    // 24 * 4
    uint moduli[24];
    uint inv_w[24];
};

struct U192 {
    ulong l0;
    ulong l1;
    ulong l2;
};

inline bool u192_ge(U192 a, U192 b) {
    if (a.l2 != b.l2) return a.l2 > b.l2;
    if (a.l1 != b.l1) return a.l1 > b.l1;
    return a.l0 >= b.l0;
}

inline bool u192_gt(U192 a, U192 b) {
    if (a.l2 != b.l2) return a.l2 > b.l2;
    if (a.l1 != b.l1) return a.l1 > b.l1;
    return a.l0 > b.l0;
}

inline U192 u192_sub(U192 a, U192 b) {
    ulong l0 = a.l0 - b.l0;
    ulong borrow0 = (a.l0 < b.l0) ? 1ul : 0ul;
    ulong tmp1 = a.l1 - b.l1;
    ulong borrow1a = (a.l1 < b.l1) ? 1ul : 0ul;
    ulong l1 = tmp1 - borrow0;
    ulong borrow1b = (tmp1 < borrow0) ? 1ul : 0ul;
    ulong l2 = a.l2 - b.l2 - (borrow1a + borrow1b);
    return { l0, l1, l2 };
}

inline U192 u192_add_mul_u64(U192 acc, U192 x, ulong k) {
    // 64x64->128 using native Metal `mulhi`
    ulong p0_lo = x.l0 * k;
    ulong p0_hi = mulhi(x.l0, k);
    ulong p1_lo = x.l1 * k;
    ulong p1_hi = mulhi(x.l1, k);
    ulong p2_lo = x.l2 * k;

    // Combine p = (p0_lo, p1_lo + p0_hi, p2_lo + p1_hi + carry)
    ulong mid = p1_lo + p0_hi;
    ulong c_mid = (mid < p1_lo) ? 1ul : 0ul;
    ulong hi = p2_lo + p1_hi + c_mid;

    // Add p into acc
    ulong l0 = acc.l0 + p0_lo;
    ulong c0 = (l0 < acc.l0) ? 1ul : 0ul;
    ulong t1 = acc.l1 + mid;
    ulong c1a = (t1 < acc.l1) ? 1ul : 0ul;
    ulong l1 = t1 + c0;
    ulong c1b = (l1 < t1) ? 1ul : 0ul;
    ulong l2 = acc.l2 + hi + c1a + c1b;
    return { l0, l1, l2 };
}

// Packs exact unsigned 192-bit integer `mag` with sign bit `neg` and binary exponent offset `exp_off`
// directly into an IEEE-754 binary64 (`double`) bit pattern stored as `ulong`!
inline ulong u192_to_ieee754_f64_bits(U192 mag, bool neg, int exp_off) {
    if ((mag.l0 | mag.l1 | mag.l2) == 0ul) {
        return 0ul;
    }
    uint bit_len;
    if (mag.l2 != 0ul) {
        bit_len = 192u - (uint)clz(mag.l2);
    } else if (mag.l1 != 0ul) {
        bit_len = 128u - (uint)clz(mag.l1);
    } else {
        bit_len = 64u - (uint)clz(mag.l0);
    }

    ulong top53;
    bool round_bit = false;
    bool sticky = false;
    if (bit_len <= 53u) {
        top53 = mag.l0 << (53u - bit_len);
    } else {
        uint shift = bit_len - 53u;
        ulong rem_word = 0ul;
        bool low_nz = false;
        if (shift >= 128u) {
            uint s = shift - 128u;
            top53 = mag.l2 >> s;
            rem_word = (s == 0u) ? 0ul : (mag.l2 << (64u - s));
            low_nz = ((mag.l1 | mag.l0) != 0ul);
        } else if (shift >= 64u) {
            uint s = shift - 64u;
            top53 = (s == 0u) ? mag.l1 : ((mag.l2 << (64u - s)) | (mag.l1 >> s));
            rem_word = (s == 0u) ? mag.l0 : ((mag.l1 << (64u - s)) | (mag.l0 >> s));
            low_nz = (s != 0u) && ((mag.l0 << (64u - s)) != 0ul);
        } else {
            uint s = shift;
            top53 = ((mag.l1 << (64u - s)) | (mag.l0 >> s));
            rem_word = mag.l0 << (64u - s);
            low_nz = false;
        }
        round_bit = (rem_word >> 63u) != 0ul;
        sticky = ((rem_word << 1u) != 0ul) || low_nz;
    }

    int carry = 0;
    if (round_bit && (sticky || ((top53 & 1ul) != 0ul))) {
        top53 += 1ul;
        if (top53 == (1ul << 53u)) {
            top53 >>= 1u;
            carry = 1;
        }
    }

    int unbiased_exp = (int)(bit_len - 1u) + exp_off + carry;
    int biased = unbiased_exp + 1023;
    if (biased <= 0) {
        return 0ul; // underflow to zero
    }
    if (biased >= 2047) {
        return (neg ? (1ul << 63u) : 0ul) | (0x7fful << 52u); // inf
    }
    ulong sign_bit = neg ? (1ul << 63u) : 0ul;
    ulong exp_bits = ((ulong)biased) << 52u;
    ulong frac_bits = top53 & 0x000ffffffffffffful;
    return sign_bit | exp_bits | frac_bits;
}

// 3. GPU-resident Exact U192 CRT Reconstruct -> IEEE-754 f64 bit-packed output!
kernel void ozaki_crt_u192_to_f64bits(
    device const ushort* residues [[buffer(0)]], // layout: [mod_idx * (M*N) + idx]
    device const int* e_a         [[buffer(1)]],
    device const int* e_b         [[buffer(2)]],
    device ulong* c_f64_bits      [[buffer(3)]],
    constant CrtParams& p         [[buffer(4)]],
    uint2 gid                     [[thread_position_in_grid]]
) {
    uint j = gid.x;
    uint i = gid.y;
    if (i >= p.m_rows || j >= p.n_cols) return;

    uint mn = p.m_rows * p.n_cols;
    uint idx = i * p.n_cols + j;

    U192 s = { 0ul, 0ul, 0ul };
    for (uint l = 0u; l < p.num_mod; ++l) {
        uint r = (uint)residues[l * mn + idx];
        uint y = (r * p.inv_w[l]) % p.moduli[l];
        if (y != 0u) {
            uint base = l * 4u;
            s = u192_add_mul_u64(s, { p.m_div[base], p.m_div[base + 1u], p.m_div[base + 2u] }, (ulong)y);
        }
    }

    // Constant-time reduction modulo M
    for (uint k = 0u; k < 5u; ++k) {
        uint base = k * 4u;
        U192 ms = { p.m_shifts[base], p.m_shifts[base + 1u], p.m_shifts[base + 2u] };
        if (u192_ge(s, ms)) {
            s = u192_sub(s, ms);
        }
    }

    U192 m_half = { p.m_half[0], p.m_half[1], p.m_half[2] };
    U192 m_prod = { p.m_prod[0], p.m_prod[1], p.m_prod[2] };
    bool neg = u192_gt(s, m_half);
    U192 mag = neg ? u192_sub(m_prod, s) : s;

    int exp_off = e_a[i] + e_b[j] - p.two_shift;
    c_f64_bits[idx] = u192_to_ieee754_f64_bits(mag, neg, exp_off);
}
"#;

/// Live Apple Silicon Metal GPU Ozaki-II FP64 DGEMM engine.
pub struct MetalOzakiGpu {
    device: Id,
    queue: Id,
    pso_reduce: Id,
    pso_epilogue: Id,
    pso_crt: Id,
    device_name: String,
}

// SAFETY: Metal device, command queue, and compute pipeline states are thread-safe per Apple docs.
unsafe impl Send for MetalOzakiGpu {}
unsafe impl Sync for MetalOzakiGpu {}

impl Drop for MetalOzakiGpu {
    fn drop(&mut self) {
        // SAFETY: owned Objective-C handles created via `MTLCreateSystemDefaultDevice` / `new*`.
        unsafe {
            msg_release(self.pso_crt);
            msg_release(self.pso_epilogue);
            msg_release(self.pso_reduce);
            msg_release(self.queue);
            msg_release(self.device);
        }
    }
}

impl MetalOzakiGpu {
    /// Initializes the system default Apple Metal GPU device and compiles the Ozaki-II MSL kernels.
    pub fn new() -> Result<Self, String> {
        let _pool = AutoreleasePool::new();
        // SAFETY: `MTLCreateSystemDefaultDevice` returns an owned `id<MTLDevice>` or null.
        let device = unsafe { MTLCreateSystemDefaultDevice() };
        if device.is_null() {
            return Err("No Apple Metal GPU device available".to_string());
        }

        let device_name = unsafe {
            let name_ns = msg_id(device, sel(b"name\0"));
            let utf8: unsafe extern "C" fn(Id, Sel) -> *const c_char =
                std::mem::transmute(objc_msgSend as *const ());
            let ptr = utf8(name_ns, sel(b"UTF8String\0"));
            if ptr.is_null() {
                "Apple Metal GPU".to_string()
            } else {
                CStr::from_ptr(ptr).to_string_lossy().into_owned()
            }
        };

        let queue = unsafe { msg_id(device, sel(b"newCommandQueue\0")) };
        if queue.is_null() {
            unsafe { msg_release(device) };
            return Err("Failed to create Metal command queue".to_string());
        }

        // Compile MSL source into an `MTLLibrary`.
        let library = unsafe {
            let src_ns = nsstring(OZAKI_MSL_SOURCE);
            let mut err: Id = ptr::null_mut();
            let f: unsafe extern "C" fn(Id, Sel, Id, Id, *mut Id) -> Id =
                std::mem::transmute(objc_msgSend as *const ());
            let lib = f(
                device,
                sel(b"newLibraryWithSource:options:error:\0"),
                src_ns,
                ptr::null_mut(),
                &mut err,
            );
            if lib.is_null() {
                let msg = describe_nserror(err);
                msg_release(queue);
                msg_release(device);
                return Err(format!("Failed to compile Ozaki MSL shaders: {msg}"));
            }
            lib
        };

        let make_pso = |fn_name: &str| -> Result<Id, String> {
            unsafe {
                let name_ns = nsstring(fn_name);
                let get_fn: unsafe extern "C" fn(Id, Sel, Id) -> Id =
                    std::mem::transmute(objc_msgSend as *const ());
                let func = get_fn(library, sel(b"newFunctionWithName:\0"), name_ns);
                if func.is_null() {
                    return Err(format!("MSL function `{fn_name}` not found"));
                }
                let mut err: Id = ptr::null_mut();
                let mk: unsafe extern "C" fn(Id, Sel, Id, *mut Id) -> Id =
                    std::mem::transmute(objc_msgSend as *const ());
                let pso = mk(
                    device,
                    sel(b"newComputePipelineStateWithFunction:error:\0"),
                    func,
                    &mut err,
                );
                msg_release(func);
                if pso.is_null() {
                    return Err(format!(
                        "Failed to create pipeline `{fn_name}`: {}",
                        describe_nserror(err)
                    ));
                }
                Ok(pso)
            }
        };

        let pso_reduce = make_pso("ozaki_reduce_slab_to_f16");
        let pso_epilogue = make_pso("ozaki_epilogue_mod_acc");
        let pso_crt = make_pso("ozaki_crt_u192_to_f64bits");
        unsafe { msg_release(library) };

        let (pso_reduce, pso_epilogue, pso_crt) = match (pso_reduce, pso_epilogue, pso_crt) {
            (Ok(r), Ok(e), Ok(c)) => (r, e, c),
            (r, e, c) => {
                if let Ok(p) = r {
                    unsafe { msg_release(p) };
                }
                if let Ok(p) = e {
                    unsafe { msg_release(p) };
                }
                if let Ok(p) = c {
                    unsafe { msg_release(p) };
                }
                unsafe {
                    msg_release(queue);
                    msg_release(device);
                }
                return Err(format!(
                    "Metal pipeline creation error: {:?} / {:?} / {:?}",
                    r.err(),
                    e.err(),
                    c.err()
                ));
            }
        };

        Ok(Self {
            device,
            queue,
            pso_reduce,
            pso_epilogue,
            pso_crt,
            device_name,
        })
    }

    /// Returns the hardware GPU name reported by Metal (e.g. `"Apple M6"`).
    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    /// Executes an end-to-end ETH Zurich Ozaki-II FP64 DGEMM ($C = A B$) on the Apple Metal GPU
    /// using `MPSMatrixMultiplication` (`FP16 -> FP32`) and GPU-resident MSL `Reduce`, `Epilogue`,
    /// and `U192 -> IEEE-754 f64` CRT reconstruction over zero-copy UMA shared memory.
    pub fn dgemm_f64(
        &self,
        a: &[f64],
        b: &[f64],
        m: usize,
        n: usize,
        k: usize,
        scheme: OzakiScheme,
    ) -> Result<(Vec<f64>, OzakiTimings), String> {
        let _pool = AutoreleasePool::new();
        let t_total = Instant::now();

        let moduli = scheme.moduli();
        let num_mod = moduli.len();
        if num_mod > 24 {
            return Err(format!("Too many moduli ({num_mod} > 24) for Metal CRT"));
        }
        let crt = CrtTable::new(&moduli);
        let max_slab_k = scheme.max_slab_k().min(k.max(1));
        let num_slabs = k.div_ceil(max_slab_k);

        let plane_a_elems = (m * max_slab_k).next_multiple_of(256);
        let plane_b_elems = (max_slab_k * n).next_multiple_of(256);
        // Allocate shared UMA Metal buffers (all `num_mod` FP16 planes live concurrently -> 1x read of A/B!).
        let mut buf_a_i64 = MtlBuffer::new_shared(self.device, m * k * 8)?;
        let mut buf_b_i64 = MtlBuffer::new_shared(self.device, k * n * 8)?;
        let mut buf_ea = MtlBuffer::new_shared(self.device, m * 4)?;
        let mut buf_eb = MtlBuffer::new_shared(self.device, n * 4)?;
        let buf_a_f16 = MtlBuffer::new_shared(self.device, num_mod * plane_a_elems * 2)?;
        let buf_b_f16 = MtlBuffer::new_shared(self.device, num_mod * plane_b_elems * 2)?;
        let buf_gemm_f32 = MtlBuffer::new_shared(self.device, m * n * 4)?;
        let buf_res_u16 = MtlBuffer::new_shared(self.device, num_mod * m * n * 2)?;
        let buf_c_f64 = MtlBuffer::new_shared(self.device, m * n * 8)?;

        // Phase 1: Scale & quantize A, B -> exact 53-bit signed i64 directly in UMA shared memory.
        let t_scale = Instant::now();
        let (e_a, e_b) = compute_operand_exponents(a, b, m, n, k);
        unsafe {
            buf_ea.as_slice_mut::<i32>(m).copy_from_slice(&e_a);
            buf_eb.as_slice_mut::<i32>(n).copy_from_slice(&e_b);
            let a_dst = buf_a_i64.as_slice_mut::<i64>(m * k);
            a_dst.par_chunks_mut(k).enumerate().for_each(|(i, row)| {
                let sh = 52 - e_a[i];
                let src = &a[i * k..(i + 1) * k];
                for p in 0..k {
                    row[p] = ldexp_f64(src[p], sh).round() as i64;
                }
            });
            let b_dst = buf_b_i64.as_slice_mut::<i64>(k * n);
            b_dst.par_chunks_mut(n).enumerate().for_each(|(p, row)| {
                let src = &b[p * n..(p + 1) * n];
                for j in 0..n {
                    row[j] = ldexp_f64(src[j], 52 - e_b[j]).round() as i64;
                }
            });
        }
        let scale_ms = t_scale.elapsed().as_secs_f64() * 1e3;

        // Build constant CRT parameter block.
        let mut gpu_crt = GpuCrtParams {
            num_mod: num_mod as u32,
            m_rows: m as u32,
            n_cols: n as u32,
            two_shift: 104,
            m_prod: crt.m_prod.limbs,
            _pad0: 0,
            m_half: crt.m_half.limbs,
            _pad1: 0,
            m_shifts: [[0; 4]; 5],
            m_div: [[0; 4]; 24],
            moduli: [1; 24],
            inv_w: [0; 24],
        };
        for (i, ms) in crt.m_shifts.iter().enumerate() {
            gpu_crt.m_shifts[i] = [ms.limbs[0], ms.limbs[1], ms.limbs[2], 0];
        }
        for i in 0..num_mod {
            let d = crt.m_div[i].limbs;
            gpu_crt.m_div[i] = [d[0], d[1], d[2], 0];
            gpu_crt.moduli[i] = u32::from(crt.moduli[i]);
            gpu_crt.inv_w[i] = u32::from(crt.inv_w[i]);
        }

        // Phase 2: GPU Reduce + MPS FP16->FP32 GEMMs + GPU Epilogue (single command buffer per slab/all moduli).
        let t_gpu_gemm = Instant::now();
        let mn = m * n;
        let mut gemm_calls = 0usize;

        unsafe {
            let cb = msg_id(self.queue, sel(b"commandBuffer\0"));
            if cb.is_null() {
                return Err("Metal failed to create commandBuffer".to_string());
            }

            let desc_c = make_mps_matrix_desc(m, n, n * 4, MPS_DATA_TYPE_FLOAT32);
            let mat_c = make_mps_matrix(buf_gemm_f32.raw, desc_c);

            for slab in 0..num_slabs {
                let k0 = slab * max_slab_k;
                let kt = (k - k0).min(max_slab_k);
                let slab_plane_a = (m * kt).next_multiple_of(256);
                let slab_plane_b = (kt * n).next_multiple_of(256);

                // 2a. Fused single-pass GPU Reduce across all `L` moduli (reads A/B once per slab!)
                let rp_a = ReduceAllParams::new(m, kt, k, k0, 0, slab_plane_a, &moduli);
                let rp_b = ReduceAllParams::new(kt, n, n, 0, k0, slab_plane_b, &moduli);
                encode_reduce_all(cb, self.pso_reduce, buf_a_i64.raw, buf_a_f16.raw, &rp_a);
                encode_reduce_all(cb, self.pso_reduce, buf_b_i64.raw, buf_b_f16.raw, &rp_b);

                let desc_a = make_mps_matrix_desc(m, kt, kt * 2, MPS_DATA_TYPE_FLOAT16);
                let desc_b = make_mps_matrix_desc(kt, n, n * 2, MPS_DATA_TYPE_FLOAT16);
                let mps_mm = make_mps_matmul(self.device, m, n, kt);

                for (l, &mod_u16) in moduli.iter().enumerate() {
                    let mat_a = make_mps_matrix_offset(buf_a_f16.raw, l * slab_plane_a * 2, desc_a);
                    let mat_b = make_mps_matrix_offset(buf_b_f16.raw, l * slab_plane_b * 2, desc_b);
                    // 2b. MPSMatrixMultiplication (Apple Silicon hardware matrix unit FP16 -> FP32!)
                    encode_mps_matmul(mps_mm, cb, mat_a, mat_b, mat_c);
                    gemm_calls += 1;

                    // 2c. Division-free Barrett Epilogue into `buf_res_u16[l * mn..]`
                    let res_byte_off = l * mn * 2;
                    let mod_u32 = u32::from(mod_u16);
                    let inv_m = ((1u64 << 32) / u64::from(mod_u16)) as u32;
                    encode_epilogue(
                        cb,
                        self.pso_epilogue,
                        buf_gemm_f32.raw,
                        buf_res_u16.raw,
                        res_byte_off,
                        mn as u32,
                        mod_u32,
                        inv_m,
                        u32::from(slab == 0),
                    );
                    msg_release(mat_a);
                    msg_release(mat_b);
                }

                msg_release(mps_mm);
            }

            msg_release(mat_c);

            // Commit & wait so we can time GPU Reduce+GEMM+Epilogue cleanly separate from CRT Reconstruct.
            msg_void(cb, sel(b"commit\0"));
            msg_void(cb, sel(b"waitUntilCompleted\0"));
        }
        let gpu_gemm_ms = t_gpu_gemm.elapsed().as_secs_f64() * 1e3;

        // Phase 3: GPU-resident Exact U192 CRT Reconstruct -> IEEE-754 f64 bit-packed output!
        let t_crt = Instant::now();
        unsafe {
            let cb = msg_id(self.queue, sel(b"commandBuffer\0"));
            if cb.is_null() {
                return Err("Metal failed to create CRT commandBuffer".to_string());
            }
            encode_crt(
                cb,
                self.pso_crt,
                buf_res_u16.raw,
                buf_ea.raw,
                buf_eb.raw,
                buf_c_f64.raw,
                &gpu_crt,
                m as u32,
                n as u32,
            );
            msg_void(cb, sel(b"commit\0"));
            msg_void(cb, sel(b"waitUntilCompleted\0"));
        }
        let crt_ms = t_crt.elapsed().as_secs_f64() * 1e3;

        // Zero-copy read of IEEE-754 f64 values directly out of UMA shared memory!
        let out = unsafe { buf_c_f64.as_slice::<f64>(mn).to_vec() };
        let timings = OzakiTimings {
            scale_reduce_ms: scale_ms,
            gemm_ms: gpu_gemm_ms,
            crt_reconstruct_ms: crt_ms,
            total_ms: t_total.elapsed().as_secs_f64() * 1e3,
            slabs: num_slabs,
            gemm_calls,
        };
        Ok((out, timings))
    }

    /// Runs `reps` back-to-back steady-state Ozaki-II FP64 DGEMMs with pre-allocated UMA buffers
    /// and a single command buffer per call (modeling steady-state supernodal LU / batched AC panel
    /// reuse), returning the final verified result and median timings across `reps`.
    #[allow(clippy::too_many_arguments)]
    pub fn dgemm_f64_steady(
        &self,
        a: &[f64],
        b: &[f64],
        m: usize,
        n: usize,
        k: usize,
        scheme: OzakiScheme,
        reps: usize,
    ) -> Result<(Vec<f64>, OzakiTimings), String> {
        let _pool = AutoreleasePool::new();
        let moduli = scheme.moduli();
        let num_mod = moduli.len();
        if num_mod > 24 {
            return Err(format!("Too many moduli ({num_mod} > 24) for Metal CRT"));
        }
        let crt = CrtTable::new(&moduli);
        let max_slab_k = scheme.max_slab_k().min(k.max(1));
        let num_slabs = k.div_ceil(max_slab_k);
        let mn = m * n;

        let plane_a_elems = (m * max_slab_k).next_multiple_of(256);
        let plane_b_elems = (max_slab_k * n).next_multiple_of(256);
        // Pre-allocate all UMA shared buffers once (zero allocation inside the timed loop).
        let mut buf_a_i64 = MtlBuffer::new_shared(self.device, m * k * 8)?;
        let mut buf_b_i64 = MtlBuffer::new_shared(self.device, k * n * 8)?;
        let mut buf_ea = MtlBuffer::new_shared(self.device, m * 4)?;
        let mut buf_eb = MtlBuffer::new_shared(self.device, n * 4)?;
        let buf_a_f16 = MtlBuffer::new_shared(self.device, num_mod * plane_a_elems * 2)?;
        let buf_b_f16 = MtlBuffer::new_shared(self.device, num_mod * plane_b_elems * 2)?;
        let buf_gemm_f32 = MtlBuffer::new_shared(self.device, mn * 4)?;
        let buf_res_u16 = MtlBuffer::new_shared(self.device, num_mod * mn * 2)?;
        let buf_c_f64 = MtlBuffer::new_shared(self.device, mn * 8)?;

        let mut gpu_crt = GpuCrtParams {
            num_mod: num_mod as u32,
            m_rows: m as u32,
            n_cols: n as u32,
            two_shift: 104,
            m_prod: crt.m_prod.limbs,
            _pad0: 0,
            m_half: crt.m_half.limbs,
            _pad1: 0,
            m_shifts: [[0; 4]; 5],
            m_div: [[0; 4]; 24],
            moduli: [1; 24],
            inv_w: [0; 24],
        };
        for (i, ms) in crt.m_shifts.iter().enumerate() {
            gpu_crt.m_shifts[i] = [ms.limbs[0], ms.limbs[1], ms.limbs[2], 0];
        }
        for i in 0..num_mod {
            let d = crt.m_div[i].limbs;
            gpu_crt.m_div[i] = [d[0], d[1], d[2], 0];
            gpu_crt.moduli[i] = u32::from(crt.moduli[i]);
            gpu_crt.inv_w[i] = u32::from(crt.inv_w[i]);
        }

        // Pre-build MPS matrix wrappers & matmul descriptors once per slab size & modulus plane.
        let desc_c = unsafe { make_mps_matrix_desc(m, n, n * 4, MPS_DATA_TYPE_FLOAT32) };
        let mat_c = unsafe { make_mps_matrix(buf_gemm_f32.raw, desc_c) };
        struct SlabPlan {
            rp_a: ReduceAllParams,
            rp_b: ReduceAllParams,
            mats_a: Vec<Id>,
            mats_b: Vec<Id>,
            mps_mm: Id,
        }
        let mut slab_objs: Vec<SlabPlan> = Vec::with_capacity(num_slabs);
        for slab in 0..num_slabs {
            let k0 = slab * max_slab_k;
            let kt = (k - k0).min(max_slab_k);
            let slab_plane_a = (m * kt).next_multiple_of(256);
            let slab_plane_b = (kt * n).next_multiple_of(256);
            let rp_a = ReduceAllParams::new(m, kt, k, k0, 0, slab_plane_a, &moduli);
            let rp_b = ReduceAllParams::new(kt, n, n, 0, k0, slab_plane_b, &moduli);
            unsafe {
                let desc_a = make_mps_matrix_desc(m, kt, kt * 2, MPS_DATA_TYPE_FLOAT16);
                let desc_b = make_mps_matrix_desc(kt, n, n * 2, MPS_DATA_TYPE_FLOAT16);
                let mut mats_a = Vec::with_capacity(num_mod);
                let mut mats_b = Vec::with_capacity(num_mod);
                for l in 0..num_mod {
                    mats_a.push(make_mps_matrix_offset(
                        buf_a_f16.raw,
                        l * slab_plane_a * 2,
                        desc_a,
                    ));
                    mats_b.push(make_mps_matrix_offset(
                        buf_b_f16.raw,
                        l * slab_plane_b * 2,
                        desc_b,
                    ));
                }
                let mps_mm = make_mps_matmul(self.device, m, n, kt);
                slab_objs.push(SlabPlan {
                    rp_a,
                    rp_b,
                    mats_a,
                    mats_b,
                    mps_mm,
                });
            }
        }
        let inv_moduli: Vec<u32> = moduli
            .iter()
            .map(|&m_u16| ((1u64 << 32) / u64::from(m_u16)) as u32)
            .collect();

        let mut run_once = |profile_split: bool| -> Result<OzakiTimings, String> {
            let _inner_pool = AutoreleasePool::new();
            let t_tot = Instant::now();
            let t_scale = Instant::now();
            let (e_a, e_b) = compute_operand_exponents(a, b, m, n, k);
            unsafe {
                buf_ea.as_slice_mut::<i32>(m).copy_from_slice(&e_a);
                buf_eb.as_slice_mut::<i32>(n).copy_from_slice(&e_b);
                let a_dst = buf_a_i64.as_slice_mut::<i64>(m * k);
                a_dst.par_chunks_mut(k).enumerate().for_each(|(i, row)| {
                    let sh = 52 - e_a[i];
                    let src = &a[i * k..(i + 1) * k];
                    for p in 0..k {
                        row[p] = ldexp_f64(src[p], sh).round() as i64;
                    }
                });
                let b_dst = buf_b_i64.as_slice_mut::<i64>(k * n);
                b_dst.par_chunks_mut(n).enumerate().for_each(|(p, row)| {
                    let src = &b[p * n..(p + 1) * n];
                    for j in 0..n {
                        row[j] = ldexp_f64(src[j], 52 - e_b[j]).round() as i64;
                    }
                });
            }
            let scale_ms = t_scale.elapsed().as_secs_f64() * 1e3;

            let t_gpu = Instant::now();
            let mut gemm_calls = 0usize;
            let crt_ms;
            unsafe {
                let cb = msg_id(self.queue, sel(b"commandBuffer\0"));
                if cb.is_null() {
                    return Err("Metal failed to create commandBuffer".to_string());
                }
                for (slab, sp) in slab_objs.iter().enumerate() {
                    encode_reduce_all(cb, self.pso_reduce, buf_a_i64.raw, buf_a_f16.raw, &sp.rp_a);
                    encode_reduce_all(cb, self.pso_reduce, buf_b_i64.raw, buf_b_f16.raw, &sp.rp_b);
                    for (l, &mod_u16) in moduli.iter().enumerate() {
                        encode_mps_matmul(sp.mps_mm, cb, sp.mats_a[l], sp.mats_b[l], mat_c);
                        gemm_calls += 1;
                        encode_epilogue(
                            cb,
                            self.pso_epilogue,
                            buf_gemm_f32.raw,
                            buf_res_u16.raw,
                            l * mn * 2,
                            mn as u32,
                            u32::from(mod_u16),
                            inv_moduli[l],
                            u32::from(slab == 0),
                        );
                    }
                }
                if profile_split {
                    msg_void(cb, sel(b"commit\0"));
                    msg_void(cb, sel(b"waitUntilCompleted\0"));
                    let t_c = Instant::now();
                    let cb2 = msg_id(self.queue, sel(b"commandBuffer\0"));
                    encode_crt(
                        cb2,
                        self.pso_crt,
                        buf_res_u16.raw,
                        buf_ea.raw,
                        buf_eb.raw,
                        buf_c_f64.raw,
                        &gpu_crt,
                        m as u32,
                        n as u32,
                    );
                    msg_void(cb2, sel(b"commit\0"));
                    msg_void(cb2, sel(b"waitUntilCompleted\0"));
                    crt_ms = t_c.elapsed().as_secs_f64() * 1e3;
                } else {
                    encode_crt(
                        cb,
                        self.pso_crt,
                        buf_res_u16.raw,
                        buf_ea.raw,
                        buf_eb.raw,
                        buf_c_f64.raw,
                        &gpu_crt,
                        m as u32,
                        n as u32,
                    );
                    msg_void(cb, sel(b"commit\0"));
                    msg_void(cb, sel(b"waitUntilCompleted\0"));
                    crt_ms = 0.0;
                }
            }
            let gpu_ms = t_gpu.elapsed().as_secs_f64() * 1e3 - crt_ms;
            Ok(OzakiTimings {
                scale_reduce_ms: scale_ms,
                gemm_ms: gpu_ms,
                crt_reconstruct_ms: crt_ms,
                total_ms: t_tot.elapsed().as_secs_f64() * 1e3,
                slabs: num_slabs,
                gemm_calls,
            })
        };

        // 1 untimed warmup
        let _ = run_once(false)?;
        // 1 split-profiled run for phase percentages
        let split = run_once(true)?;
        // `reps` fused single-command-buffer runs for accurate median end-to-end throughput
        let mut samples = Vec::with_capacity(reps.max(1));
        for _ in 0..reps.max(1) {
            samples.push(run_once(false)?);
        }
        samples.sort_by(|x, y| x.total_ms.total_cmp(&y.total_ms));
        let mut med = samples[samples.len() / 2];
        med.crt_reconstruct_ms = split.crt_reconstruct_ms;
        med.gemm_ms = split.gemm_ms;

        // Release pre-built MPS handles
        unsafe {
            for sp in slab_objs {
                msg_release(sp.mps_mm);
                for ma in sp.mats_a {
                    msg_release(ma);
                }
                for mb in sp.mats_b {
                    msg_release(mb);
                }
            }
            msg_release(mat_c);
        }

        let out = unsafe { buf_c_f64.as_slice::<f64>(mn).to_vec() };
        Ok((out, med))
    }
}

unsafe fn describe_nserror(err: Id) -> String {
    if err.is_null() {
        return "unknown Metal error".to_string();
    }
    let desc = unsafe { msg_id(err, sel(b"localizedDescription\0")) };
    if desc.is_null() {
        return "unknown Metal error".to_string();
    }
    let utf8: unsafe extern "C" fn(Id, Sel) -> *const c_char =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    let p = unsafe { utf8(desc, sel(b"UTF8String\0")) };
    if p.is_null() {
        "unknown Metal error".to_string()
    } else {
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }
}

unsafe fn make_mps_matrix_desc(rows: usize, cols: usize, row_bytes: usize, dt: u32) -> Id {
    let c = unsafe { cls(b"MPSMatrixDescriptor\0") };
    let f: unsafe extern "C" fn(Id, Sel, usize, usize, usize, u32) -> Id =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    unsafe {
        f(
            c,
            sel(b"matrixDescriptorWithRows:columns:rowBytes:dataType:\0"),
            rows,
            cols,
            row_bytes,
            dt,
        )
    }
}

unsafe fn make_mps_matrix(buf: Id, desc: Id) -> Id {
    let c = unsafe { cls(b"MPSMatrix\0") };
    let alloc = unsafe { msg_id(c, sel(b"alloc\0")) };
    let f: unsafe extern "C" fn(Id, Sel, Id, Id) -> Id =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    unsafe { f(alloc, sel(b"initWithBuffer:descriptor:\0"), buf, desc) }
}

unsafe fn make_mps_matrix_offset(buf: Id, offset: usize, desc: Id) -> Id {
    let c = unsafe { cls(b"MPSMatrix\0") };
    let alloc = unsafe { msg_id(c, sel(b"alloc\0")) };
    let f: unsafe extern "C" fn(Id, Sel, Id, usize, Id) -> Id =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    unsafe {
        f(
            alloc,
            sel(b"initWithBuffer:offset:descriptor:\0"),
            buf,
            offset,
            desc,
        )
    }
}

unsafe fn make_mps_matmul(device: Id, m: usize, n: usize, k: usize) -> Id {
    let c = unsafe { cls(b"MPSMatrixMultiplication\0") };
    let alloc = unsafe { msg_id(c, sel(b"alloc\0")) };
    let f: unsafe extern "C" fn(Id, Sel, Id, bool, bool, usize, usize, usize, f64, f64) -> Id =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    unsafe {
        f(
            alloc,
            sel(b"initWithDevice:transposeLeft:transposeRight:resultRows:resultColumns:interiorColumns:alpha:beta:\0"),
            device,
            false,
            false,
            m,
            n,
            k,
            1.0,
            0.0,
        )
    }
}

unsafe fn encode_mps_matmul(mm: Id, cb: Id, a: Id, b: Id, c: Id) {
    let f: unsafe extern "C" fn(Id, Sel, Id, Id, Id, Id) =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    unsafe {
        f(
            mm,
            sel(b"encodeToCommandBuffer:leftMatrix:rightMatrix:resultMatrix:\0"),
            cb,
            a,
            b,
            c,
        );
    }
}

unsafe fn encode_reduce_all(cb: Id, pso: Id, src_buf: Id, dst_buf: Id, params: &ReduceAllParams) {
    let enc = unsafe { msg_id(cb, sel(b"computeCommandEncoder\0")) };
    let set_pso: unsafe extern "C" fn(Id, Sel, Id) =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    let set_buf: unsafe extern "C" fn(Id, Sel, Id, usize, usize) =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    let set_bytes: unsafe extern "C" fn(Id, Sel, *const c_void, usize, usize) =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    let dispatch: unsafe extern "C" fn(Id, Sel, MtlSize, MtlSize) =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    unsafe {
        set_pso(enc, sel(b"setComputePipelineState:\0"), pso);
        set_buf(enc, sel(b"setBuffer:offset:atIndex:\0"), src_buf, 0, 0);
        set_buf(enc, sel(b"setBuffer:offset:atIndex:\0"), dst_buf, 0, 1);
        set_bytes(
            enc,
            sel(b"setBytes:length:atIndex:\0"),
            (params as *const ReduceAllParams).cast::<c_void>(),
            std::mem::size_of::<ReduceAllParams>(),
            2,
        );
        let grid = MtlSize {
            width: params.cols as usize,
            height: params.rows as usize,
            depth: 1,
        };
        let tg = MtlSize {
            width: 16,
            height: 16,
            depth: 1,
        };
        dispatch(
            enc,
            sel(b"dispatchThreads:threadsPerThreadgroup:\0"),
            grid,
            tg,
        );
        msg_void(enc, sel(b"endEncoding\0"));
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn encode_epilogue(
    cb: Id,
    pso: Id,
    gemm_buf: Id,
    res_buf: Id,
    res_byte_off: usize,
    count: u32,
    mod_v: u32,
    inv_m: u32,
    first_slab: u32,
) {
    let enc = unsafe { msg_id(cb, sel(b"computeCommandEncoder\0")) };
    let set_pso: unsafe extern "C" fn(Id, Sel, Id) =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    let set_buf: unsafe extern "C" fn(Id, Sel, Id, usize, usize) =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    let set_bytes: unsafe extern "C" fn(Id, Sel, *const c_void, usize, usize) =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    let dispatch: unsafe extern "C" fn(Id, Sel, MtlSize, MtlSize) =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    unsafe {
        set_pso(enc, sel(b"setComputePipelineState:\0"), pso);
        set_buf(enc, sel(b"setBuffer:offset:atIndex:\0"), gemm_buf, 0, 0);
        set_buf(
            enc,
            sel(b"setBuffer:offset:atIndex:\0"),
            res_buf,
            res_byte_off,
            1,
        );
        set_bytes(
            enc,
            sel(b"setBytes:length:atIndex:\0"),
            &count as *const u32 as *const c_void,
            4,
            2,
        );
        set_bytes(
            enc,
            sel(b"setBytes:length:atIndex:\0"),
            &mod_v as *const u32 as *const c_void,
            4,
            3,
        );
        set_bytes(
            enc,
            sel(b"setBytes:length:atIndex:\0"),
            &inv_m as *const u32 as *const c_void,
            4,
            4,
        );
        set_bytes(
            enc,
            sel(b"setBytes:length:atIndex:\0"),
            &first_slab as *const u32 as *const c_void,
            4,
            5,
        );
        let grid = MtlSize {
            width: count as usize,
            height: 1,
            depth: 1,
        };
        let tg = MtlSize {
            width: 256,
            height: 1,
            depth: 1,
        };
        dispatch(
            enc,
            sel(b"dispatchThreads:threadsPerThreadgroup:\0"),
            grid,
            tg,
        );
        msg_void(enc, sel(b"endEncoding\0"));
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn encode_crt(
    cb: Id,
    pso: Id,
    res_buf: Id,
    ea_buf: Id,
    eb_buf: Id,
    out_buf: Id,
    params: &GpuCrtParams,
    m: u32,
    n: u32,
) {
    let enc = unsafe { msg_id(cb, sel(b"computeCommandEncoder\0")) };
    let set_pso: unsafe extern "C" fn(Id, Sel, Id) =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    let set_buf: unsafe extern "C" fn(Id, Sel, Id, usize, usize) =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    let set_bytes: unsafe extern "C" fn(Id, Sel, *const c_void, usize, usize) =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    let dispatch: unsafe extern "C" fn(Id, Sel, MtlSize, MtlSize) =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    unsafe {
        set_pso(enc, sel(b"setComputePipelineState:\0"), pso);
        set_buf(enc, sel(b"setBuffer:offset:atIndex:\0"), res_buf, 0, 0);
        set_buf(enc, sel(b"setBuffer:offset:atIndex:\0"), ea_buf, 0, 1);
        set_buf(enc, sel(b"setBuffer:offset:atIndex:\0"), eb_buf, 0, 2);
        set_buf(enc, sel(b"setBuffer:offset:atIndex:\0"), out_buf, 0, 3);
        set_bytes(
            enc,
            sel(b"setBytes:length:atIndex:\0"),
            params as *const GpuCrtParams as *const c_void,
            std::mem::size_of::<GpuCrtParams>(),
            4,
        );
        let grid = MtlSize {
            width: n as usize,
            height: m as usize,
            depth: 1,
        };
        let tg = MtlSize {
            width: 16,
            height: 16,
            depth: 1,
        };
        dispatch(
            enc,
            sel(b"dispatchThreads:threadsPerThreadgroup:\0"),
            grid,
            tg,
        );
        msg_void(enc, sel(b"endEncoding\0"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ozaki::{reference_dgemm, rel_frobenius_err};

    #[test]
    fn apple_metal_gpu_ozaki_dgemm_matches_ieee754_fp64() {
        let gpu = match MetalOzakiGpu::new() {
            Ok(g) => g,
            Err(e) => {
                eprintln!("Metal GPU unavailable ({e}), skipping GPU test");
                return;
            }
        };
        let (m, n, k) = (128, 128, 128);
        let mut s = 0x1234_5678_9abc_def0u64;
        let mut next = || {
            s = s
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let u = ((s >> 11) as f64) * (1.0 / ((1u64 << 53) as f64));
            2.0 * u - 1.0
        };
        let mut a: Vec<f64> = (0..m * k).map(|_| next()).collect();
        let mut b: Vec<f64> = (0..k * n).map(|_| next()).collect();
        for i in 0..m {
            let e = ((i * 5) % 30) as i32 - 15;
            for p in 0..k {
                a[i * k + p] = ldexp_f64(a[i * k + p], e);
            }
        }
        for j in 0..n {
            let e = ((j * 7) % 30) as i32 - 15;
            for p in 0..k {
                b[p * n + j] = ldexp_f64(b[p * n + j], e);
            }
        }

        let c_ref = reference_dgemm(&a, &b, m, n, k);
        let (c_gpu, t) = gpu
            .dgemm_f64(&a, &b, m, n, k, OzakiScheme::MetalFp16Slab16)
            .expect("Metal GPU Ozaki-II DGEMM");
        let err = rel_frobenius_err(&c_gpu, &c_ref);
        assert!(
            err < 1e-14,
            "Metal GPU ({}) Ozaki-II rel frob err = {err:.3e} (timings={t:?})",
            gpu.device_name()
        );
    }
}
