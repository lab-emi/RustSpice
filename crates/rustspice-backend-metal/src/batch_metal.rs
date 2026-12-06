//! Native Apple Silicon Metal GPU Batched DC Operating-Point Newton Solver (`df64` precision).
//!
//! Solves thousands to millions of independent SPICE parameter corners in parallel on Apple
//! Silicon GPUs over `MTLResourceStorageModeShared` Unified Memory Architecture (UMA) buffers
//! with zero PCIe copy overhead.
//!
//! Each GPU thread solves one corner from the flattened [`BatchPlan`] (`pu: &[u32]`, `pf: &[f64]`)
//! using error-free double-float (`df64` = `float2`, ~48-bit / ~14.5-digit precision compiled with
//! `fastMathEnabled = NO`) so KCL residuals (`res_reltol = 1e-9`) and static-pivot LU factors match
//! the CPU `f64` solver to `< 1e-11` relative error without requiring hardware FP64 ALUs.
//! Any corner encountering extreme diode exponentials (`arg > 80`), singular static pivots, or
//! non-convergence returns its status code and is seamlessly re-solved on CPU in exact `f64`.

#![cfg(target_os = "macos")]

use std::ffi::{c_char, c_void, CStr, CString};
use std::ptr;
use std::sync::Mutex;

use rayon::prelude::*;

type Id = *mut c_void;
type Sel = *mut c_void;

const MTL_RESOURCE_STORAGE_MODE_SHARED: usize = 0;

#[repr(C)]
#[derive(Clone, Copy)]
struct MtlSize {
    width: usize,
    height: usize,
    depth: usize,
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
unsafe fn msg_u64(obj: Id, s: Sel) -> u64 {
    let f: unsafe extern "C" fn(Id, Sel) -> u64 = std::mem::transmute(objc_msgSend as *const ());
    unsafe { f(obj, s) }
}

#[inline]
unsafe fn msg_usize(obj: Id, s: Sel) -> usize {
    let f: unsafe extern "C" fn(Id, Sel) -> usize = std::mem::transmute(objc_msgSend as *const ());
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

#[inline]
unsafe fn nsstring_to_rust(ns: Id) -> String {
    if ns.is_null() {
        return String::new();
    }
    let f: unsafe extern "C" fn(Id, Sel) -> *const c_char =
        std::mem::transmute(objc_msgSend as *const ());
    let cstr = unsafe { f(ns, sel(b"UTF8String\0")) };
    if cstr.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(cstr).to_string_lossy().into_owned() }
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
        // SAFETY: `self.0` came from `objc_autoreleasePoolPush`.
        unsafe { objc_autoreleasePoolPop(self.0) };
    }
}

struct MtlBuffer {
    raw: Id,
    len_bytes: usize,
}

// SAFETY: `MtlBuffer` is owned exclusively and synchronized via `Mutex` / GPU wait barriers.
unsafe impl Send for MtlBuffer {}
// SAFETY: access is serialized through `&mut` inside `Mutex<CachedBuffers>`.
unsafe impl Sync for MtlBuffer {}

impl MtlBuffer {
    fn new_shared(device: Id, len_bytes: usize) -> Result<Self, String> {
        let len = len_bytes.max(16);
        let f: unsafe extern "C" fn(Id, Sel, usize, usize) -> Id =
            // SAFETY: exact ARM64 `objc_msgSend` signature for `newBufferWithLength:options:`.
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

    fn ensure_capacity(buf: &mut Option<Self>, device: Id, needed: usize) -> Result<(), String> {
        let need = needed.max(16);
        if buf.as_ref().is_none_or(|b| b.len_bytes < need) {
            *buf = Some(Self::new_shared(device, need)?);
        }
        Ok(())
    }

    fn contents_ptr(&self) -> *mut c_void {
        // SAFETY: `self.raw` is a valid shared `MTLBuffer`.
        unsafe { msg_id(self.raw, sel(b"contents\0")) }
    }

    unsafe fn as_slice_mut<T>(&mut self, count: usize) -> &mut [T] {
        debug_assert!(count * std::mem::size_of::<T>() <= self.len_bytes);
        // SAFETY: caller guarantees alignment and bounds within `self.len_bytes`.
        unsafe { std::slice::from_raw_parts_mut(self.contents_ptr() as *mut T, count) }
    }

    unsafe fn as_slice<T>(&self, count: usize) -> &[T] {
        debug_assert!(count * std::mem::size_of::<T>() <= self.len_bytes);
        // SAFETY: caller guarantees alignment and bounds within `self.len_bytes`.
        unsafe { std::slice::from_raw_parts(self.contents_ptr() as *const T, count) }
    }
}

impl Drop for MtlBuffer {
    fn drop(&mut self) {
        // SAFETY: `self.raw` was allocated by `newBufferWithLength:options:`.
        unsafe { msg_release(self.raw) };
    }
}

#[inline]
fn f64_to_df64(v: f64) -> [f32; 2] {
    let hi = v as f32;
    let lo = if hi.is_finite() {
        (v - f64::from(hi)) as f32
    } else {
        0.0
    };
    [hi, lo]
}

#[inline]
fn df64_to_f64(v: [f32; 2]) -> f64 {
    f64::from(v[0]) + f64::from(v[1])
}

/// Solutions returned by [`MetalBatchSolver::solve_plan`].
#[derive(Clone, Debug, Default)]
pub struct MetalBatchSolution {
    pub dim: usize,
    pub x: Vec<f64>,
    pub status: Vec<u32>,
    pub iterations: Vec<u32>,
}

#[derive(Default)]
struct CachedBuffers {
    pu: Option<MtlBuffer>,
    pf: Option<MtlBuffer>,
    params: Option<MtlBuffer>,
    work: Option<MtlBuffer>,
    out: Option<MtlBuffer>,
}

/// Batched DC Newton solver executing in `df64` precision on Apple Silicon Metal GPU.
pub struct MetalBatchSolver {
    device: Id,
    queue: Id,
    pso: Id,
    max_threads_per_tg: usize,
    device_name: String,
    recommended_working_set_bytes: usize,
    /// Optional per-launch device memory budget in bytes (`None`: half of recommended working set, capped at 2 GiB).
    pub launch_budget: Option<usize>,
    cache: Mutex<CachedBuffers>,
}

// SAFETY: Metal device, command queue, and immutable compute pipeline state are thread-safe per
// Apple Metal documentation; mutable buffer reuse is protected by `self.cache: Mutex<_>`.
unsafe impl Send for MetalBatchSolver {}
// SAFETY: see above.
unsafe impl Sync for MetalBatchSolver {}

impl std::fmt::Debug for MetalBatchSolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MetalBatchSolver")
            .field("device_name", &self.device_name)
            .field(
                "recommended_working_set_bytes",
                &self.recommended_working_set_bytes,
            )
            .field("launch_budget", &self.launch_budget)
            .finish()
    }
}

impl Drop for MetalBatchSolver {
    fn drop(&mut self) {
        if let Ok(mut c) = self.cache.lock() {
            c.pu = None;
            c.pf = None;
            c.params = None;
            c.work = None;
            c.out = None;
        }
        // SAFETY: owned Metal objects created in `MetalBatchSolver::new`.
        unsafe {
            msg_release(self.pso);
            msg_release(self.queue);
            msg_release(self.device);
        }
    }
}

impl MetalBatchSolver {
    /// Initializes the default Apple Silicon Metal device and compiles the precise DF64 batch kernel.
    pub fn new() -> Result<Self, String> {
        let _pool = AutoreleasePool::new();
        // SAFETY: standard macOS Metal framework entry point.
        let device = unsafe { MTLCreateSystemDefaultDevice() };
        if device.is_null() {
            return Err("no Metal GPU device available".to_owned());
        }
        let device_name = unsafe { nsstring_to_rust(msg_id(device, sel(b"name\0"))) };
        let recommended_working_set_bytes =
            unsafe { msg_u64(device, sel(b"recommendedMaxWorkingSetSize\0")) } as usize;
        let queue = unsafe { msg_id(device, sel(b"newCommandQueue\0")) };
        if queue.is_null() {
            unsafe { msg_release(device) };
            return Err("Metal failed to create command queue".to_owned());
        }

        // Compile with `fastMathEnabled = NO` so Knuth TwoSum and Dekker/FMA TwoProd are preserved.
        let opts_cls = unsafe { cls(b"MTLCompileOptions\0") };
        let opts = unsafe { msg_id(msg_id(opts_cls, sel(b"alloc\0")), sel(b"init\0")) };
        if !opts.is_null() {
            let set_fm: unsafe extern "C" fn(Id, Sel, u8) =
                unsafe { std::mem::transmute(objc_msgSend as *const ()) };
            unsafe { set_fm(opts, sel(b"setFastMathEnabled:\0"), 0u8) };
        }

        let mut err: Id = ptr::null_mut();
        let new_lib: unsafe extern "C" fn(Id, Sel, Id, Id, *mut Id) -> Id =
            unsafe { std::mem::transmute(objc_msgSend as *const ()) };
        let src_ns = unsafe { nsstring(BATCH_NEWTON_METAL_MSL) };
        let lib = unsafe {
            new_lib(
                device,
                sel(b"newLibraryWithSource:options:error:\0"),
                src_ns,
                opts,
                &mut err,
            )
        };
        unsafe { msg_release(opts) };
        if lib.is_null() {
            let msg = if !err.is_null() {
                unsafe { nsstring_to_rust(msg_id(err, sel(b"localizedDescription\0"))) }
            } else {
                "unknown MSL compilation error".to_owned()
            };
            unsafe {
                msg_release(queue);
                msg_release(device);
            }
            return Err(format!("Metal batch_newton MSL compile failed: {msg}"));
        }

        let new_fn: unsafe extern "C" fn(Id, Sel, Id) -> Id =
            unsafe { std::mem::transmute(objc_msgSend as *const ()) };
        let fn_name = unsafe { nsstring("batch_newton_dc_metal") };
        let func = unsafe { new_fn(lib, sel(b"newFunctionWithName:\0"), fn_name) };
        unsafe { msg_release(lib) };
        if func.is_null() {
            unsafe {
                msg_release(queue);
                msg_release(device);
            }
            return Err("Metal function `batch_newton_dc_metal` not found".to_owned());
        }

        let mut pso_err: Id = ptr::null_mut();
        let new_pso: unsafe extern "C" fn(Id, Sel, Id, *mut Id) -> Id =
            unsafe { std::mem::transmute(objc_msgSend as *const ()) };
        let pso = unsafe {
            new_pso(
                device,
                sel(b"newComputePipelineStateWithFunction:error:\0"),
                func,
                &mut pso_err,
            )
        };
        unsafe { msg_release(func) };
        if pso.is_null() {
            let msg = if !pso_err.is_null() {
                unsafe { nsstring_to_rust(msg_id(pso_err, sel(b"localizedDescription\0"))) }
            } else {
                "unknown pipeline error".to_owned()
            };
            unsafe {
                msg_release(queue);
                msg_release(device);
            }
            return Err(format!("Metal pipeline creation failed: {msg}"));
        }

        let max_threads_per_tg =
            unsafe { msg_usize(pso, sel(b"maxTotalThreadsPerThreadgroup\0")) }.clamp(32, 256);

        Ok(Self {
            device,
            queue,
            pso,
            max_threads_per_tg,
            device_name,
            recommended_working_set_bytes,
            launch_budget: None,
            cache: Mutex::new(CachedBuffers::default()),
        })
    }

    /// Apple Silicon GPU device name (e.g. `"Apple M6"`).
    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    /// Maximum corners per launch fitting inside `budget_bytes`.
    pub fn corners_per_launch(
        slots: usize,
        nparam: usize,
        corners: usize,
        budget_bytes: usize,
    ) -> usize {
        let per_corner = 8 * (slots + nparam) + 8;
        let k = (budget_bytes / per_corner.max(1)).max(64);
        k.min(corners.max(1))
    }

    /// Solves every corner in `params` (`params[j * corners + c]`) on the Metal GPU using the
    /// flattened plan `(pu, pf, dim, nparam, slots)`.
    #[allow(clippy::too_many_arguments)]
    pub fn solve_plan(
        &self,
        pu: &[u32],
        pf: &[f64],
        dim: usize,
        nparam: usize,
        slots: usize,
        params: &[f64],
        corners: usize,
        budget_bytes: Option<usize>,
    ) -> Result<MetalBatchSolution, String> {
        if params.len() != nparam * corners {
            return Err(format!(
                "params length {} does not match nparam ({nparam}) * corners ({corners})",
                params.len()
            ));
        }
        let mut out = MetalBatchSolution {
            dim,
            x: vec![0.0; dim * corners],
            status: vec![0; corners],
            iterations: vec![0; corners],
        };
        if corners == 0 {
            return Ok(out);
        }
        let _pool = AutoreleasePool::new();
        let budget = budget_bytes
            .or(self.launch_budget)
            .unwrap_or_else(|| (self.recommended_working_set_bytes / 2).clamp(64 << 20, 2 << 30));
        let chunk = Self::corners_per_launch(slots, nparam, corners, budget);
        if chunk > u32::MAX as usize {
            return Err("too many corners per Metal launch".to_owned());
        }

        let mut cache = self
            .cache
            .lock()
            .map_err(|_| "MetalBatchSolver cache mutex poisoned".to_owned())?;
        MtlBuffer::ensure_capacity(&mut cache.pu, self.device, pu.len() * 4)?;
        MtlBuffer::ensure_capacity(&mut cache.pf, self.device, pf.len() * 8)?;
        MtlBuffer::ensure_capacity(&mut cache.params, self.device, (chunk * nparam).max(1) * 8)?;
        MtlBuffer::ensure_capacity(&mut cache.work, self.device, (chunk * slots).max(1) * 8)?;
        MtlBuffer::ensure_capacity(&mut cache.out, self.device, (2 * chunk).max(2) * 4)?;

        // Write plan arrays once directly into UMA shared buffers.
        unsafe {
            cache
                .pu
                .as_mut()
                .expect("pu buf")
                .as_slice_mut::<u32>(pu.len())
                .copy_from_slice(pu);
            let pf_dst = cache
                .pf
                .as_mut()
                .expect("pf buf")
                .as_slice_mut::<[f32; 2]>(pf.len());
            for (dst, &src) in pf_dst.iter_mut().zip(pf.iter()) {
                *dst = f64_to_df64(src);
            }
        }

        let pu_raw = cache.pu.as_ref().expect("pu").raw;
        let pf_raw = cache.pf.as_ref().expect("pf").raw;
        let work_raw = cache.work.as_ref().expect("work").raw;
        let out_raw = cache.out.as_ref().expect("out").raw;

        let mut c0 = 0usize;
        while c0 < corners {
            let k = chunk.min(corners - c0);
            // Convert chunk parameters directly into UMA shared buffer (parallel across slots/corners).
            if nparam > 0 {
                let p_dst = unsafe {
                    cache
                        .params
                        .as_mut()
                        .expect("params buf")
                        .as_slice_mut::<[f32; 2]>(k * nparam)
                };
                if k * nparam >= 4096 {
                    p_dst
                        .par_chunks_mut(k)
                        .enumerate()
                        .for_each(|(j, dst_slot)| {
                            let src_slot = &params[j * corners + c0..j * corners + c0 + k];
                            for (d, &s) in dst_slot.iter_mut().zip(src_slot.iter()) {
                                *d = f64_to_df64(s);
                            }
                        });
                } else {
                    for j in 0..nparam {
                        let src_slot = &params[j * corners + c0..j * corners + c0 + k];
                        let dst_slot = &mut p_dst[j * k..(j + 1) * k];
                        for (d, &s) in dst_slot.iter_mut().zip(src_slot.iter()) {
                            *d = f64_to_df64(s);
                        }
                    }
                }
            }

            let params_raw = cache.params.as_ref().expect("params").raw;
            let k_u32 = k as u32;
            let tg_width = self.max_threads_per_tg.min(64).min(k.max(1));

            // Dispatch single compute pass over `k` corners.
            unsafe {
                let cb = msg_id(self.queue, sel(b"commandBuffer\0"));
                if cb.is_null() {
                    return Err("Metal failed to create commandBuffer".to_owned());
                }
                let enc = msg_id(cb, sel(b"computeCommandEncoder\0"));
                if enc.is_null() {
                    return Err("Metal failed to create computeCommandEncoder".to_owned());
                }
                let set_pso: unsafe extern "C" fn(Id, Sel, Id) =
                    std::mem::transmute(objc_msgSend as *const ());
                set_pso(enc, sel(b"setComputePipelineState:\0"), self.pso);

                let set_buf: unsafe extern "C" fn(Id, Sel, Id, usize, usize) =
                    std::mem::transmute(objc_msgSend as *const ());
                set_buf(enc, sel(b"setBuffer:offset:atIndex:\0"), pu_raw, 0, 0);
                set_buf(enc, sel(b"setBuffer:offset:atIndex:\0"), pf_raw, 0, 1);
                set_buf(enc, sel(b"setBuffer:offset:atIndex:\0"), params_raw, 0, 2);
                set_buf(enc, sel(b"setBuffer:offset:atIndex:\0"), work_raw, 0, 3);
                set_buf(enc, sel(b"setBuffer:offset:atIndex:\0"), out_raw, 0, 4);

                let set_bytes: unsafe extern "C" fn(Id, Sel, *const c_void, usize, usize) =
                    std::mem::transmute(objc_msgSend as *const ());
                set_bytes(
                    enc,
                    sel(b"setBytes:length:atIndex:\0"),
                    (&k_u32 as *const u32).cast::<c_void>(),
                    std::mem::size_of::<u32>(),
                    5,
                );

                let dispatch: unsafe extern "C" fn(Id, Sel, MtlSize, MtlSize) =
                    std::mem::transmute(objc_msgSend as *const ());
                dispatch(
                    enc,
                    sel(b"dispatchThreads:threadsPerThreadgroup:\0"),
                    MtlSize {
                        width: k,
                        height: 1,
                        depth: 1,
                    },
                    MtlSize {
                        width: tg_width,
                        height: 1,
                        depth: 1,
                    },
                );
                msg_void(enc, sel(b"endEncoding\0"));
                msg_void(cb, sel(b"commit\0"));
                msg_void(cb, sel(b"waitUntilCompleted\0"));
            }

            // Read solutions directly out of UMA shared memory (zero GPU->CPU memcpy!).
            let work_slice = unsafe {
                cache
                    .work
                    .as_ref()
                    .expect("work")
                    .as_slice::<[f32; 2]>(dim * k)
            };
            let out_slice = unsafe { cache.out.as_ref().expect("out").as_slice::<u32>(2 * k) };

            let out_x_chunk = &mut out.x[c0 * dim..(c0 + k) * dim];
            let out_st_chunk = &mut out.status[c0..c0 + k];
            let out_it_chunk = &mut out.iterations[c0..c0 + k];

            if k >= 2048 {
                out_x_chunk
                    .par_chunks_mut(dim)
                    .zip(out_st_chunk.par_iter_mut())
                    .zip(out_it_chunk.par_iter_mut())
                    .enumerate()
                    .for_each(|(c, ((xc, st), it))| {
                        for i in 0..dim {
                            xc[i] = df64_to_f64(work_slice[i * k + c]);
                        }
                        *st = out_slice[2 * c];
                        *it = out_slice[2 * c + 1];
                    });
            } else {
                for c in 0..k {
                    let xc = &mut out_x_chunk[c * dim..(c + 1) * dim];
                    for i in 0..dim {
                        xc[i] = df64_to_f64(work_slice[i * k + c]);
                    }
                    out_st_chunk[c] = out_slice[2 * c];
                    out_it_chunk[c] = out_slice[2 * c + 1];
                }
            }

            c0 += k;
        }

        Ok(out)
    }
}

/// Complete DF64 Metal Shading Language port of `rustspice-backend-cuda-simt/kernels/batch_newton.rs`.
/// Compiled with `fastMathEnabled = NO` for exact Knuth `TwoSum` and FMA `TwoProd`.
const BATCH_NEWTON_METAL_MSL: &str = r#"
#include <metal_stdlib>
using namespace metal;

// Plan header offsets (identical to batch_newton.rs::hdr)
constant uint H_N            = 0;
constant uint H_NUM_NODES    = 1;
constant uint H_NNZ          = 2;
constant uint H_LU_NNZ       = 3;
constant uint H_NDCOND       = 4;
constant uint H_NDRHS        = 5;
constant uint H_NDIODE       = 6;
constant uint H_NOPS         = 7;
constant uint H_NPARAM       = 8;
constant uint H_MAX_ITERS    = 9;
constant uint H_NVSRC        = 10;
constant uint H_NFILL        = 11;
constant uint H_BOX_TIGHT    = 12;
constant uint H_BOX_RELEASE  = 13;
constant uint H_ROW_PTR      = 14;
constant uint H_ROW_COL      = 15;
constant uint H_ROW_LU       = 16;
constant uint H_JAC_DPTR     = 17;
constant uint H_JAC_DSRC     = 18;
constant uint H_JAC_LU       = 19;
constant uint H_RHS_DPTR     = 20;
constant uint H_RHS_DSRC     = 21;
constant uint H_OPS          = 22;
constant uint H_DIAG         = 23;
constant uint H_L_PTR        = 24;
constant uint H_L_TERMS      = 25;
constant uint H_U_PTR        = 26;
constant uint H_U_TERMS      = 27;
constant uint H_FILL         = 28;
constant uint H_ROW_POS      = 29;
constant uint H_X_PERM       = 30;
constant uint H_DIODES       = 31;
constant uint H_PARAMS       = 32;
constant uint H_VSRC_DYN     = 33;
constant uint H_F_JAC_STATIC = 34;
constant uint H_F_JAC_DSIGN  = 35;
constant uint H_F_RHS_STATIC = 36;
constant uint H_F_RHS_DSIGN  = 37;
constant uint H_F_DCOND0     = 38;
constant uint H_F_DRHS0      = 39;
constant uint H_F_DIODE_IS   = 40;
constant uint H_F_DIODE_N    = 41;
constant uint H_F_VSRC       = 42;
constant uint H_NMOS         = 43;
constant uint H_NJUNC        = 44;
constant uint H_MOS          = 45;
constant uint H_MOS_PARAM    = 46;
constant uint H_JUNCS        = 47;
constant uint H_F_MOS        = 48;
constant uint H_F_JUNC       = 49;

// Float plan header offsets (identical to batch_newton.rs::fhdr)
constant uint F_VT         = 0;
constant uint F_GMIN       = 1;
constant uint F_RELTOL     = 2;
constant uint F_VNTOL      = 3;
constant uint F_ABSTOL     = 4;
constant uint F_RES_RELTOL = 5;

// LU op kinds
constant uint OP_INVERT_PIVOT     = 0;
constant uint OP_SCALE_MULTIPLIER = 1;

// Param slot kinds
constant uint PARAM_COND     = 0;
constant uint PARAM_RHSB     = 1;
constant uint PARAM_DIODE_IS = 2;
constant uint PARAM_DIODE_N  = 3;

// Status codes
constant uint ST_CONVERGED      = 0;
constant uint ST_NO_CONVERGENCE = 1;
constant uint ST_SINGULAR       = 2;
constant uint ST_NON_FINITE     = 3;
constant uint ST_EXP_RANGE      = 4;

// --- Double-float (`float2`: .x = hi, .y = lo) error-free primitives ---
constant float2 DF_ZERO  = float2(0.0f, 0.0f);
constant float2 DF_ONE   = float2(1.0f, 0.0f);
constant float2 DF_HALF  = float2(0.5f, 0.0f);
constant float2 DF_TWO   = float2(2.0f, 0.0f);
constant float2 DF_THREE = float2(3.0f, 0.0f);
constant float2 DF_LN2   = float2(6.931471825e-01f, -1.904654212e-09f);
constant float2 DF_SQRT2 = float2(1.414213538e+00f,  2.420323497e-08f);
constant float2 DF_E     = float2(2.718281746e+00f,  8.254840367e-08f);

constant float2 DF_INV_F2  = float2(5.000000000e-01f,  0.000000000e+00f);
constant float2 DF_INV_F3  = float2(1.666666716e-01f, -4.967053879e-09f);
constant float2 DF_INV_F4  = float2(4.166666791e-02f, -1.241763470e-09f);
constant float2 DF_INV_F5  = float2(8.333333768e-03f, -4.346172033e-10f);
constant float2 DF_INV_F6  = float2(1.388888923e-03f, -3.363109444e-11f);
constant float2 DF_INV_F7  = float2(1.984127011e-04f, -2.725596875e-12f);
constant float2 DF_INV_F8  = float2(2.480158764e-05f, -3.406996094e-13f);
constant float2 DF_INV_F9  = float2(2.755731884e-06f,  3.793571224e-14f);
constant float2 DF_INV_F10 = float2(2.755731998e-07f, -7.575112209e-15f);
constant float2 DF_INV_F11 = float2(2.505210794e-08f,  4.417623045e-16f);

// Above exp(80) ~ 5.5e34 approaches FLT_MAX (3.4e38); hand off extreme corners to CPU f64.
constant float METAL_EXP_ARG_MAX = 80.0f;

inline float2 quick_two_sum(float a, float b) {
    float s = a + b;
    float e = b - (s - a);
    return float2(s, e);
}

inline float2 two_sum(float a, float b) {
    float s = a + b;
    float bb = s - a;
    float e = (a - (s - bb)) + (b - bb);
    return float2(s, e);
}

inline float2 two_prod(float a, float b) {
    float p = a * b;
    float e = fma(a, b, -p);
    return float2(p, e);
}

inline float2 df_neg(float2 a) {
    return float2(-a.x, -a.y);
}

inline float2 df_abs(float2 a) {
    return (a.x < 0.0f || (a.x == 0.0f && a.y < 0.0f)) ? df_neg(a) : a;
}

inline bool df_lt(float2 a, float2 b) {
    return (a.x < b.x) || (a.x == b.x && a.y < b.y);
}

inline bool df_le(float2 a, float2 b) {
    return (a.x < b.x) || (a.x == b.x && a.y <= b.y);
}

inline bool df_gt(float2 a, float2 b) {
    return df_lt(b, a);
}

inline bool df_ge(float2 a, float2 b) {
    return df_le(b, a);
}

inline float2 df_max(float2 a, float2 b) {
    return df_gt(a, b) ? a : b;
}

inline float2 df_min(float2 a, float2 b) {
    return df_lt(a, b) ? a : b;
}

inline bool df_is_finite(float2 a) {
    return isfinite(a.x) && isfinite(a.y);
}

inline float2 df_add(float2 a, float2 b) {
    float2 s = two_sum(a.x, b.x);
    float2 t = two_sum(a.y, b.y);
    s.y += t.x;
    s = quick_two_sum(s.x, s.y);
    s.y += t.y;
    return quick_two_sum(s.x, s.y);
}

inline float2 df_sub(float2 a, float2 b) {
    return df_add(a, df_neg(b));
}

inline float2 df_mul(float2 a, float2 b) {
    float2 p = two_prod(a.x, b.x);
    p.y += fma(a.x, b.y, a.y * b.x);
    return quick_two_sum(p.x, p.y);
}

inline float2 df_div(float2 a, float2 b) {
    float q1 = a.x / b.x;
    float2 r = df_sub(a, df_mul(float2(q1, 0.0f), b));
    float q2 = r.x / b.x;
    r = df_sub(r, df_mul(float2(q2, 0.0f), b));
    float q3 = r.x / b.x;
    float2 q = quick_two_sum(q1, q2);
    return df_add(q, float2(q3, 0.0f));
}

inline float2 df_sqrt(float2 a) {
    if (a.x <= 0.0f) return DF_ZERO;
    float x = sqrt(a.x);
    float2 xdf = float2(x, 0.0f);
    return df_mul(DF_HALF, df_add(xdf, df_div(a, xdf)));
}

inline float2 df_exp(float2 a, thread bool& overflow) {
    if (a.x > METAL_EXP_ARG_MAX) {
        overflow = true;
        return float2(INFINITY, 0.0f);
    }
    if (a.x < -85.0f) {
        return DF_ZERO;
    }
    float kf = rint(a.x * 1.4426950408889634f);
    int k = (int)kf;
    float2 r = df_sub(a, df_mul(float2(kf, 0.0f), DF_LN2));
    // 11th-order Horner polynomial on |r| <= 0.347 (accuracy < 1e-14)
    float2 p = DF_INV_F11;
    p = df_add(df_mul(p, r), DF_INV_F10);
    p = df_add(df_mul(p, r), DF_INV_F9);
    p = df_add(df_mul(p, r), DF_INV_F8);
    p = df_add(df_mul(p, r), DF_INV_F7);
    p = df_add(df_mul(p, r), DF_INV_F6);
    p = df_add(df_mul(p, r), DF_INV_F5);
    p = df_add(df_mul(p, r), DF_INV_F4);
    p = df_add(df_mul(p, r), DF_INV_F3);
    p = df_add(df_mul(p, r), DF_INV_F2);
    p = df_add(df_mul(p, r), DF_ONE);
    p = df_add(df_mul(p, r), DF_ONE);
    return float2(ldexp(p.x, k), ldexp(p.y, k));
}

inline float2 df_ln(float2 a) {
    if (a.x <= 0.0f) return float2(-INFINITY, 0.0f);
    float2 y = float2(log(a.x), 0.0f);
    bool dummy = false;
    float2 ey = df_exp(y, dummy);
    float2 num = df_sub(a, ey);
    float2 den = df_add(a, ey);
    return df_add(y, df_mul(DF_TWO, df_div(num, den)));
}

inline float2 pnjlim_df(float2 vnew, float2 vold, float2 vt, float2 vcrit) {
    float2 two_vt = df_add(vt, vt);
    if (df_gt(vnew, vcrit) && df_gt(df_abs(df_sub(vnew, vold)), two_vt)) {
        if (vold.x > 0.0f) {
            float2 arg = df_add(DF_ONE, df_div(df_sub(vnew, vold), vt));
            if (arg.x > 0.0f) {
                return df_add(vold, df_mul(vt, df_ln(arg)));
            } else {
                return vcrit;
            }
        } else {
            return df_mul(vt, df_ln(df_div(vnew, vt)));
        }
    }
    return vnew;
}

inline float2 corner_val(
    uint slot,
    float2 plan_val,
    device const float2* params,
    uint pstride,
    uint pcorner
) {
    if (slot == 0) return plan_val;
    return params[(slot - 1) * pstride + pcorner];
}

inline float2 ld_w(device float2* w, uint stride, uint c, uint s) {
    return w[s * stride + c];
}

inline void st_w(device float2* w, uint stride, uint c, uint s, float2 v) {
    w[s * stride + c] = v;
}

inline float2 ld_node(device float2* w, uint stride, uint c, uint base, uint node) {
    return (node == 0) ? DF_ZERO : ld_w(w, stride, c, base + node - 1);
}

inline bool factors_stable_df(
    device const uint* pu,
    device float2* w,
    uint stride,
    uint c,
    uint s_lu,
    float2 max_a
) {
    uint n = pu[H_N];
    if ((max_a.x == 0.0f && max_a.y == 0.0f) || n == 0) return false;
    uint diag = pu[H_DIAG];
    uint l_ptr = pu[H_L_PTR];
    uint l_terms = pu[H_L_TERMS];
    uint u_ptr = pu[H_U_PTR];
    uint u_terms = pu[H_U_TERMS];
    float2 inv_min = float2(INFINITY, 0.0f);
    float2 inv_max = DF_ZERO;
    for (uint k = 0; k < n; ++k) {
        float2 d = ld_w(w, stride, c, s_lu + pu[diag + k]);
        if (!df_is_finite(d)) return false;
        float2 b = df_abs(d);
        inv_min = df_min(inv_min, b);
        inv_max = df_max(inv_max, b);
    }
    if (inv_min.x == 0.0f && inv_min.y == 0.0f) return false;
    float2 max_lu = DF_ZERO;
    uint ln = pu[l_ptr + n];
    for (uint t = 0; t < ln; ++t) {
        float2 v = ld_w(w, stride, c, s_lu + pu[l_terms + 2 * t + 1]);
        if (!df_is_finite(v)) return false;
        max_lu = df_max(max_lu, df_abs(v));
    }
    uint un = pu[u_ptr + n];
    for (uint t = 0; t < un; ++t) {
        float2 v = ld_w(w, stride, c, s_lu + pu[u_terms + 2 * t + 1]);
        if (!df_is_finite(v)) return false;
        max_lu = df_max(max_lu, df_abs(v));
    }
    float2 max_u_diag = df_div(DF_ONE, inv_min);
    float2 min_piv    = df_div(DF_ONE, inv_max);
    // Exact DF64 bounds for 1e12 and 1e-12 (avoids f32 rounding 1e-12 to 9.9999997e-13!)
    float2 growth_lim = df_mul(float2(1.0e12f, -3.2768e4f), max_a);
    float2 piv_lim    = df_mul(float2(9.999999960041972e-13f, 3.99580279e-21f), max_a);
    return df_le(df_max(max_lu, max_u_diag), growth_lim) && df_ge(min_piv, piv_lim);
}

kernel void batch_newton_dc_metal(
    device const uint*   pu      [[buffer(0)]],
    device const float2* pf      [[buffer(1)]],
    device const float2* params  [[buffer(2)]],
    device float2*       work    [[buffer(3)]],
    device uint*         out_st  [[buffer(4)]],
    constant uint&       corners [[buffer(5)]],
    uint                 c       [[thread_position_in_grid]]
) {
    if (c >= corners) return;

    uint n           = pu[H_N];
    uint num_nodes   = pu[H_NUM_NODES];
    uint nnz         = pu[H_NNZ];
    uint lu_nnz      = pu[H_LU_NNZ];
    uint ndcond      = pu[H_NDCOND];
    uint ndrhs       = pu[H_NDRHS];
    uint ndiode      = pu[H_NDIODE];
    uint nops        = pu[H_NOPS];
    uint nparam      = pu[H_NPARAM];
    uint max_iters   = pu[H_MAX_ITERS];
    uint nvsrc       = pu[H_NVSRC];
    uint nfill       = pu[H_NFILL];
    bool box_tight   = pu[H_BOX_TIGHT] != 0;
    uint box_release = pu[H_BOX_RELEASE];

    uint row_ptr      = pu[H_ROW_PTR];
    uint row_col      = pu[H_ROW_COL];
    uint row_lu       = pu[H_ROW_LU];
    uint jac_dptr     = pu[H_JAC_DPTR];
    uint jac_dsrc     = pu[H_JAC_DSRC];
    uint jac_lu       = pu[H_JAC_LU];
    uint rhs_dptr     = pu[H_RHS_DPTR];
    uint rhs_dsrc     = pu[H_RHS_DSRC];
    uint ops          = pu[H_OPS];
    uint diag         = pu[H_DIAG];
    uint l_ptr        = pu[H_L_PTR];
    uint l_terms      = pu[H_L_TERMS];
    uint u_ptr        = pu[H_U_PTR];
    uint u_terms      = pu[H_U_TERMS];
    uint fill         = pu[H_FILL];
    uint row_pos      = pu[H_ROW_POS];
    uint x_perm       = pu[H_X_PERM];
    uint diodes       = pu[H_DIODES];
    uint pslots       = pu[H_PARAMS];
    uint vsrc_dyn     = pu[H_VSRC_DYN];
    uint f_jac_static = pu[H_F_JAC_STATIC];
    uint f_jac_dsign  = pu[H_F_JAC_DSIGN];
    uint f_rhs_static = pu[H_F_RHS_STATIC];
    uint f_rhs_dsign  = pu[H_F_RHS_DSIGN];
    uint f_dcond0     = pu[H_F_DCOND0];
    uint f_drhs0      = pu[H_F_DRHS0];
    uint f_dis        = pu[H_F_DIODE_IS];
    uint f_dn         = pu[H_F_DIODE_N];
    uint f_vsrc       = pu[H_F_VSRC];
    uint nmos         = pu[H_NMOS];
    uint njunc        = pu[H_NJUNC];
    uint mos          = pu[H_MOS];
    uint mos_param    = pu[H_MOS_PARAM];
    uint juncs        = pu[H_JUNCS];
    uint f_mos        = pu[H_F_MOS];
    uint f_junc       = pu[H_F_JUNC];

    float2 vt         = pf[F_VT];
    float2 gmin       = pf[F_GMIN];
    float2 reltol     = pf[F_RELTOL];
    float2 vntol      = pf[F_VNTOL];
    float2 abstol     = pf[F_ABSTOL];
    float2 res_reltol = pf[F_RES_RELTOL];

    // Workspace slot offsets
    uint s_x     = 0;
    uint s_dx    = s_x + n;
    uint s_dcond = s_dx + n;
    uint s_drhs  = s_dcond + ndcond;
    uint s_lu    = s_drhs + ndrhs;
    uint s_vd    = s_lu + lu_nnz;
    uint s_dis   = s_vd + ndiode;
    uint s_dn    = s_dis + ndiode;
    uint s_vj    = s_dn + ndiode;

    // Initialize dynamic values and apply this corner's parameters
    for (uint k = 0; k < ndcond; ++k) st_w(work, corners, c, s_dcond + k, pf[f_dcond0 + k]);
    for (uint k = 0; k < ndrhs;  ++k) st_w(work, corners, c, s_drhs + k,  pf[f_drhs0 + k]);
    for (uint d = 0; d < ndiode; ++d) {
        st_w(work, corners, c, s_dis + d, pf[f_dis + d]);
        st_w(work, corners, c, s_dn + d,  pf[f_dn + d]);
        st_w(work, corners, c, s_vd + d,  DF_ZERO);
    }
    for (uint j = 0; j < nparam; ++j) {
        float2 v = params[j * corners + c];
        uint kind = pu[pslots + 2 * j];
        uint idx  = pu[pslots + 2 * j + 1];
        if      (kind == PARAM_COND)     st_w(work, corners, c, s_dcond + idx, v);
        else if (kind == PARAM_RHSB)     st_w(work, corners, c, s_drhs + idx, v);
        else if (kind == PARAM_DIODE_IS) st_w(work, corners, c, s_dis + idx, v);
        else if (kind == PARAM_DIODE_N)  st_w(work, corners, c, s_dn + idx, v);
    }
    for (uint j = 0; j < njunc; ++j) st_w(work, corners, c, s_vj + j, DF_ZERO);
    for (uint i = 0; i < n;     ++i) st_w(work, corners, c, s_x + i,  DF_ZERO);

    // Source voltage box
    float2 v_min = DF_ZERO;
    float2 v_max = DF_ZERO;
    for (uint k = 0; k < nvsrc; ++k) {
        uint dyn = pu[vsrc_dyn + k];
        float2 v = (dyn > 0) ? ld_w(work, corners, c, s_drhs + dyn - 1) : pf[f_vsrc + k];
        v_min = df_min(v_min, v);
        v_max = df_max(v_max, v);
    }
    float2 box_lo;
    float2 box_hi;
    float2 vspan = df_sub(v_max, v_min);
    if (box_tight && vspan.x > 0.0f) {
        box_lo = v_min;
        box_hi = v_max;
    } else {
        float2 span = df_max(vspan, float2(5.0f, 0.0f));
        box_lo = df_sub(v_min, span);
        box_hi = df_add(v_max, span);
    }
    bool box_active = true;
    uint box_streak = 0;
    bool prev_step_converged = false;

    for (uint iter = 1; iter <= max_iters; ++iter) {
        bool limited = false;
        bool exp_ovf = false;

        // 1a. Plain diodes
        for (uint d = 0; d < ndiode; ++d) {
            uint anode   = pu[diodes + 4 * d];
            uint cathode = pu[diodes + 4 * d + 1];
            float2 vd_raw = df_sub(ld_node(work, corners, c, s_x, anode), ld_node(work, corners, c, s_x, cathode));
            float2 is_v   = ld_w(work, corners, c, s_dis + d);
            float2 n_vt   = df_mul(ld_w(work, corners, c, s_dn + d), vt);
            float2 vcrit  = df_mul(n_vt, df_ln(df_div(n_vt, df_mul(DF_SQRT2, is_v))));
            float2 vd     = pnjlim_df(vd_raw, ld_w(work, corners, c, s_vd + d), n_vt, vcrit);
            float2 inv_nvt = df_div(DF_ONE, n_vt);
            float2 arg = df_mul(vd, inv_nvt);
            if (df_gt(df_abs(df_sub(vd, vd_raw)), float2(1e-14f, 0.0f)) || arg.x > METAL_EXP_ARG_MAX) {
                limited = true;
            }
            st_w(work, corners, c, s_vd + d, vd);

            float2 id;
            float2 gd;
            float2 neg3 = df_mul(float2(-3.0f, 0.0f), n_vt);
            if (df_ge(vd, neg3)) {
                float2 ev = df_exp(arg, exp_ovf);
                if (exp_ovf) {
                    out_st[2 * c]     = ST_EXP_RANGE;
                    out_st[2 * c + 1] = iter;
                    return;
                }
                id = df_add(df_mul(is_v, df_sub(ev, DF_ONE)), df_mul(gmin, vd));
                gd = df_add(df_mul(df_mul(is_v, inv_nvt), ev), gmin);
            } else {
                float2 rarg = df_div(df_mul(DF_THREE, n_vt), df_mul(vd, DF_E));
                float2 rarg3 = df_mul(df_mul(rarg, rarg), rarg);
                id = df_add(df_mul(df_neg(is_v), df_add(DF_ONE, rarg3)), df_mul(gmin, vd));
                gd = df_add(df_div(df_mul(df_mul(is_v, DF_THREE), rarg3), vd), gmin);
            }
            st_w(work, corners, c, s_dcond + pu[diodes + 4 * d + 2], gd);
            st_w(work, corners, c, s_drhs  + pu[diodes + 4 * d + 3], df_sub(id, df_mul(gd, vd)));
        }

        // 1b. Level-1 MOSFETs
        for (uint m = 0; m < nmos; ++m) {
            uint u  = mos + 10 * m;
            uint fm = f_mos + 8 * m;
            uint mp = mos_param + 5 * m;

            float2 vd_n = ld_node(work, corners, c, s_x, pu[u]);
            float2 vg_n = ld_node(work, corners, c, s_x, pu[u + 1]);
            float2 vs_n = ld_node(work, corners, c, s_x, pu[u + 2]);
            float2 vb_n = ld_node(work, corners, c, s_x, pu[u + 3]);

            float2 pol    = pf[fm];
            float2 kp     = corner_val(pu[mp + 3], pf[fm + 1], params, corners, c);
            float2 w_m    = corner_val(pu[mp],     pf[fm + 2], params, corners, c);
            float2 l_m    = corner_val(pu[mp + 1], pf[fm + 3], params, corners, c);
            float2 vto    = corner_val(pu[mp + 2], pf[fm + 4], params, corners, c);
            float2 gamma  = pf[fm + 5];
            float2 phi    = df_max(pf[fm + 6], DF_ZERO);
            float2 lambda = corner_val(pu[mp + 4], pf[fm + 7], params, corners, c);

            float2 vds_signed = df_mul(pol, df_sub(vd_n, vs_n));
            bool reversed = vds_signed.x < 0.0f;
            float2 mode = reversed ? float2(-1.0f, 0.0f) : DF_ONE;
            float2 vds = reversed ? df_neg(vds_signed) : vds_signed;
            float2 vgs = reversed ? df_mul(pol, df_sub(vg_n, vd_n)) : df_mul(pol, df_sub(vg_n, vs_n));
            float2 vbs = reversed ? df_mul(pol, df_sub(vb_n, vd_n)) : df_mul(pol, df_sub(vb_n, vs_n));

            float2 beta = df_mul(kp, df_div(w_m, l_m));
            float2 vt0  = df_mul(pol, vto);
            float2 von  = vt0;
            float2 d_von_d_vbs = DF_ZERO;
            if (gamma.x > 0.0f) {
                float2 sqrt_phi = df_sqrt(phi);
                if (df_le(vbs, DF_ZERO)) {
                    float2 sarg = df_sqrt(df_max(df_sub(phi, vbs), float2(1e-30f, 0.0f)));
                    von = df_add(vt0, df_mul(gamma, df_sub(sarg, sqrt_phi)));
                    d_von_d_vbs = df_div(df_neg(gamma), df_mul(DF_TWO, sarg));
                } else if (sqrt_phi.x > 0.0f) {
                    float2 denom = df_mul(DF_TWO, sqrt_phi);
                    von = df_sub(vt0, df_div(df_mul(gamma, vbs), denom));
                    d_von_d_vbs = df_div(df_neg(gamma), denom);
                }
            }
            float2 clm = df_add(DF_ONE, df_mul(lambda, vds));
            float2 v_ov = df_sub(vgs, von);
            float2 cdrain = DF_ZERO;
            float2 gm     = DF_ZERO;
            float2 gds    = DF_ZERO;
            if (df_gt(v_ov, DF_ZERO)) {
                if (df_lt(vds, v_ov)) {
                    float2 core = df_mul(vds, df_sub(v_ov, df_mul(DF_HALF, vds)));
                    cdrain = df_mul(df_mul(beta, core), clm);
                    gm     = df_mul(df_mul(beta, vds), clm);
                    gds    = df_add(
                        df_mul(df_mul(beta, df_sub(v_ov, vds)), clm),
                        df_mul(df_mul(beta, lambda), core)
                    );
                } else {
                    float2 core = df_mul(DF_HALF, df_mul(v_ov, v_ov));
                    cdrain = df_mul(df_mul(beta, core), clm);
                    gm     = df_mul(df_mul(beta, v_ov), clm);
                    gds    = df_mul(df_mul(beta, lambda), core);
                }
            }
            float2 gmbs = df_mul(df_neg(gm), d_von_d_vbs);
            float2 id_m = df_mul(df_mul(pol, mode), cdrain);
            float2 ieq_m;
            if (!reversed) {
                ieq_m = df_sub(
                    df_sub(
                        df_sub(id_m, df_mul(gm, df_sub(vg_n, vs_n))),
                        df_mul(gmbs, df_sub(vb_n, vs_n))
                    ),
                    df_mul(gds, df_sub(vd_n, vs_n))
                );
                st_w(work, corners, c, s_dcond + pu[u + 4], gm);
                st_w(work, corners, c, s_dcond + pu[u + 5], gds);
                st_w(work, corners, c, s_dcond + pu[u + 6], gmbs);
                st_w(work, corners, c, s_dcond + pu[u + 7], DF_ZERO);
                st_w(work, corners, c, s_dcond + pu[u + 8], DF_ZERO);
            } else {
                ieq_m = df_sub(
                    df_add(
                        df_add(id_m, df_mul(gm, df_sub(vg_n, vd_n))),
                        df_mul(gmbs, df_sub(vb_n, vd_n))
                    ),
                    df_mul(gds, df_sub(vd_n, vs_n))
                );
                st_w(work, corners, c, s_dcond + pu[u + 4], DF_ZERO);
                st_w(work, corners, c, s_dcond + pu[u + 5], gds);
                st_w(work, corners, c, s_dcond + pu[u + 6], DF_ZERO);
                st_w(work, corners, c, s_dcond + pu[u + 7], df_neg(gm));
                st_w(work, corners, c, s_dcond + pu[u + 8], df_neg(gmbs));
            }
            st_w(work, corners, c, s_drhs + pu[u + 9], ieq_m);
        }

        // 1c. Plain junctions (bulk junctions)
        for (uint j = 0; j < njunc; ++j) {
            uint u  = juncs + 5 * j;
            uint fj = f_junc + 6 * j;
            float2 raw   = df_sub(ld_node(work, corners, c, s_x, pu[u]), ld_node(work, corners, c, s_x, pu[u + 1]));
            float2 is_j  = pf[fj];
            float2 nvt_j = pf[fj + 1];
            float2 inv_nvt_j = pf[fj + 2];
            float2 g_sat = pf[fj + 3];
            float2 vcrit = pf[fj + 4];
            float2 vd_j;
            if (df_gt(raw, vcrit)) {
                vd_j = pnjlim_df(raw, ld_w(work, corners, c, s_vj + j), nvt_j, vcrit);
                if (vd_j.x != raw.x || vd_j.y != raw.y || df_gt(vd_j, df_mul(float2(METAL_EXP_ARG_MAX, 0.0f), nvt_j))) {
                    limited = true;
                }
            } else {
                vd_j = raw;
            }
            st_w(work, corners, c, s_vj + j, vd_j);

            float2 g_j;
            float2 ieq_j;
            if (df_lt(vd_j, df_mul(float2(-40.0f, 0.0f), nvt_j))) {
                g_j   = gmin;
                ieq_j = df_neg(is_j);
            } else {
                float2 arg = df_mul(vd_j, inv_nvt_j);
                float2 em1;
                float2 e_v;
                if (fabs(arg.x) < 1e-3f) {
                    float2 t = df_add(DF_INV_F4, df_mul(arg, DF_INV_F5));
                    t = df_add(DF_INV_F3, df_mul(arg, t));
                    t = df_add(DF_INV_F2, df_mul(arg, t));
                    t = df_add(DF_ONE, df_mul(arg, t));
                    em1 = df_mul(arg, t);
                    e_v = df_add(DF_ONE, em1);
                } else {
                    e_v = df_exp(arg, exp_ovf);
                    if (exp_ovf) {
                        out_st[2 * c]     = ST_EXP_RANGE;
                        out_st[2 * c + 1] = iter;
                        return;
                    }
                    em1 = df_sub(e_v, DF_ONE);
                }
                g_j = df_add(df_mul(g_sat, e_v), gmin);
                ieq_j = df_sub(df_add(df_mul(is_j, em1), df_mul(gmin, vd_j)), df_mul(g_j, vd_j));
            }
            uint cs = s_dcond + pu[u + 2];
            uint rs = s_drhs  + pu[u + 3];
            if (pu[u + 4] == 0) {
                st_w(work, corners, c, cs, g_j);
                st_w(work, corners, c, rs, ieq_j);
            } else {
                st_w(work, corners, c, cs, df_add(ld_w(work, corners, c, cs), g_j));
                st_w(work, corners, c, rs, df_add(ld_w(work, corners, c, rs), df_mul(pf[fj + 5], ieq_j)));
            }
        }

        // 2. Jacobian gather straight into LU workspace
        for (uint f = 0; f < nfill; ++f) {
            st_w(work, corners, c, s_lu + pu[fill + f], DF_ZERO);
        }
        float2 max_a = DF_ZERO;
        bool a_finite = true;
        for (uint k = 0; k < nnz; ++k) {
            float2 acc = pf[f_jac_static + k];
            uint t0 = pu[jac_dptr + k];
            uint t1 = pu[jac_dptr + k + 1];
            for (uint t = t0; t < t1; ++t) {
                acc = df_add(acc, df_mul(pf[f_jac_dsign + t], ld_w(work, corners, c, s_dcond + pu[jac_dsrc + t])));
            }
            st_w(work, corners, c, s_lu + pu[jac_lu + k], acc);
            if (!df_is_finite(acc)) a_finite = false;
            max_a = df_max(max_a, df_abs(acc));
        }

        // 3. KCL residual r = b - J x
        bool res_ok = true;
        for (uint i = 0; i < n; ++i) {
            float2 b = pf[f_rhs_static + i];
            uint t0 = pu[rhs_dptr + i];
            uint t1 = pu[rhs_dptr + i + 1];
            for (uint t = t0; t < t1; ++t) {
                b = df_add(b, df_mul(pf[f_rhs_dsign + t], ld_w(work, corners, c, s_drhs + pu[rhs_dsrc + t])));
            }
            float2 acc = DF_ZERO;
            float2 mag = DF_ZERO;
            uint e0 = pu[row_ptr + i];
            uint e1 = pu[row_ptr + i + 1];
            for (uint e = e0; e < e1; ++e) {
                float2 term = df_mul(
                    ld_w(work, corners, c, s_lu + pu[row_lu + e]),
                    ld_w(work, corners, c, s_x  + pu[row_col + e])
                );
                acc = df_add(acc, term);
                mag = df_add(mag, df_abs(term));
            }
            float2 r = df_sub(b, acc);
            float2 tol = df_add(abstol, df_mul(res_reltol, df_add(mag, df_abs(b))));
            if (!df_is_finite(r) || df_gt(df_abs(r), tol)) {
                res_ok = false;
            }
            st_w(work, corners, c, s_dx + pu[row_pos + i], r);
        }
        if (iter > 1 && prev_step_converged && res_ok && !limited) {
            out_st[2 * c]     = ST_CONVERGED;
            out_st[2 * c + 1] = iter - 1;
            return;
        }

        // 4. Static-pivot unrolled LU factorization
        for (uint o = 0; o < nops; ++o) {
            uint kind = pu[ops + 4 * o];
            uint a = pu[ops + 4 * o + 1];
            uint b = pu[ops + 4 * o + 2];
            if (kind == OP_INVERT_PIVOT) {
                float2 piv = ld_w(work, corners, c, s_lu + a);
                if (fabs(piv.x) < 1e-30f || !df_is_finite(piv)) {
                    out_st[2 * c]     = ST_SINGULAR;
                    out_st[2 * c + 1] = iter;
                    return;
                }
                st_w(work, corners, c, s_lu + a, df_div(DF_ONE, piv));
            } else if (kind == OP_SCALE_MULTIPLIER) {
                float2 va = ld_w(work, corners, c, s_lu + a);
                float2 vb = ld_w(work, corners, c, s_lu + b);
                st_w(work, corners, c, s_lu + a, df_mul(va, vb));
            } else {
                uint idx_c = pu[ops + 4 * o + 3];
                float2 va = ld_w(work, corners, c, s_lu + a);
                float2 vb = ld_w(work, corners, c, s_lu + b);
                float2 vc = ld_w(work, corners, c, s_lu + idx_c);
                st_w(work, corners, c, s_lu + a, df_sub(va, df_mul(vb, vc)));
            }
        }
        if (!a_finite || !factors_stable_df(pu, work, corners, c, s_lu, max_a)) {
            out_st[2 * c]     = ST_SINGULAR;
            out_st[2 * c + 1] = iter;
            return;
        }

        // 5. Forward / backward triangular solve dx = J^-1 r with exact power-of-two dynamic
        //    exponent scaling (`dx_exp`), keeping every intermediate |dx| <= 1e10 so multiplying
        //    by pivots up to 1/gmin = 1e12 stays <= 1e22 << FLT_MAX (3.4e38).
        int dx_exp = 0;
        for (uint k = 0; k < n; ++k) {
            float2 xk = ld_w(work, corners, c, s_dx + k);
            while (fabs(xk.x) > 1e10f && isfinite(xk.x)) {
                for (uint j = 0; j < n; ++j) {
                    float2 v = ld_w(work, corners, c, s_dx + j);
                    st_w(work, corners, c, s_dx + j, float2(ldexp(v.x, -32), ldexp(v.y, -32)));
                }
                dx_exp += 32;
                xk = ld_w(work, corners, c, s_dx + k);
            }
            if (xk.x != 0.0f || xk.y != 0.0f) {
                uint t0 = pu[l_ptr + k];
                uint t1 = pu[l_ptr + k + 1];
                for (uint t = t0; t < t1; ++t) {
                    uint vi = pu[l_terms + 2 * t];
                    uint li = pu[l_terms + 2 * t + 1];
                    float2 cur = ld_w(work, corners, c, s_dx + vi);
                    float2 lv  = ld_w(work, corners, c, s_lu + li);
                    st_w(work, corners, c, s_dx + vi, df_sub(cur, df_mul(lv, xk)));
                }
            }
        }
        for (int ki = (int)n - 1; ki >= 0; --ki) {
            uint k = (uint)ki;
            float2 cur_k = ld_w(work, corners, c, s_dx + k);
            float2 diag_k = ld_w(work, corners, c, s_lu + pu[diag + k]);
            while (fabs(cur_k.x) > 1e10f && isfinite(cur_k.x)) {
                for (uint j = 0; j < n; ++j) {
                    float2 v = ld_w(work, corners, c, s_dx + j);
                    st_w(work, corners, c, s_dx + j, float2(ldexp(v.x, -32), ldexp(v.y, -32)));
                }
                dx_exp += 32;
                cur_k = ld_w(work, corners, c, s_dx + k);
            }
            float2 xk = df_mul(cur_k, diag_k);
            while (fabs(xk.x) > 1e10f && isfinite(xk.x)) {
                for (uint j = 0; j < n; ++j) {
                    float2 v = ld_w(work, corners, c, s_dx + j);
                    st_w(work, corners, c, s_dx + j, float2(ldexp(v.x, -32), ldexp(v.y, -32)));
                }
                dx_exp += 32;
                xk = float2(ldexp(xk.x, -32), ldexp(xk.y, -32));
            }
            st_w(work, corners, c, s_dx + k, xk);
            if (xk.x != 0.0f || xk.y != 0.0f) {
                uint t0 = pu[u_ptr + k];
                uint t1 = pu[u_ptr + k + 1];
                for (uint t = t0; t < t1; ++t) {
                    uint vi = pu[u_terms + 2 * t];
                    uint ui = pu[u_terms + 2 * t + 1];
                    float2 cur = ld_w(work, corners, c, s_dx + vi);
                    float2 uv  = ld_w(work, corners, c, s_lu + ui);
                    st_w(work, corners, c, s_dx + vi, df_sub(cur, df_mul(uv, xk)));
                }
            }
        }

        // 6. Step test & voltage box projection
        bool step_ok = true;
        bool box_binding = false;
        float2 max_step = DF_ZERO;
        for (uint i = 0; i < n; ++i) {
            float2 xi = ld_w(work, corners, c, s_x + i);
            float2 dxs = ld_w(work, corners, c, s_dx + pu[x_perm + i]);
            if (!df_is_finite(dxs)) {
                out_st[2 * c]     = ST_NON_FINITE;
                out_st[2 * c + 1] = iter;
                return;
            }
            if (dx_exp > 0 && (dxs.x != 0.0f || dxs.y != 0.0f)) {
                int eff_exp = ilogb(fabs(dxs.x)) + dx_exp;
                if (eff_exp >= 120) {
                    if (box_active) {
                        step_ok = false;
                        max_step = float2(1e30f, 0.0f);
                        if (i < num_nodes) {
                            box_binding = true;
                            st_w(work, corners, c, s_x + i, (dxs.x > 0.0f) ? box_hi : box_lo);
                        } else {
                            // Branch current enters MNA purely linearly; resetting to 0 while
                            // nodes clamp to the voltage box yields the exact branch current next iter.
                            st_w(work, corners, c, s_x + i, DF_ZERO);
                        }
                        continue;
                    }
                    out_st[2 * c]     = ST_NON_FINITE;
                    out_st[2 * c + 1] = iter;
                    return;
                }
                dxs = float2(ldexp(dxs.x, dx_exp), ldexp(dxs.y, dx_exp));
            }
            float2 next = df_add(xi, dxs);
            float2 raw_dx = df_sub(next, xi);
            if (!df_is_finite(raw_dx)) {
                out_st[2 * c]     = ST_NON_FINITE;
                out_st[2 * c + 1] = iter;
                return;
            }
            float2 dx_abs = df_abs(raw_dx);
            max_step = df_max(max_step, dx_abs);
            float2 tol = df_add(df_mul(reltol, df_max(df_abs(next), df_abs(xi))), vntol);
            if (df_gt(dx_abs, tol)) {
                step_ok = false;
            }
            float2 stored = next;
            if (i < num_nodes && box_active) {
                float2 proj = df_min(df_max(next, box_lo), box_hi);
                if (df_gt(df_abs(df_sub(next, proj)), tol)) {
                    box_binding = true;
                }
                stored = proj;
            }
            st_w(work, corners, c, s_x + i, stored);
        }
        if (box_binding) {
            box_streak += 1;
            if (box_streak >= box_release) {
                box_active = false;
            }
        } else {
            box_streak = 0;
        }
        prev_step_converged = step_ok && !box_binding;
        if (step_ok && res_ok && df_le(max_step, vntol) && !limited && !box_binding) {
            out_st[2 * c]     = ST_CONVERGED;
            out_st[2 * c + 1] = iter;
            return;
        }
    }

    out_st[2 * c]     = ST_NO_CONVERGENCE;
    out_st[2 * c + 1] = max_iters;
}
"#;
