//! OpenVAF Simulation Device Interface (OSDI v0.3 / v0.4) dynamic runtime for loading and
//! executing compiled industrial Verilog-A compact models (`PSP103`, `BSIM4`, `BSIM-CMG`,
//! `HiSIM`, custom Verilog-A devices) as shared libraries (`.osdi` / `.so` / `.dylib` / `.dll`),
//! alongside metadata descriptors.

use std::cell::Cell;
use std::ffi::{c_char, c_void, CStr};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use libloading::Library;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};

use crate::error::{SimError, SimResult};
use crate::ext::ChargeState;
use crate::soa::DeviceSoaBuffer;

/// OSDI ABI major version constant.
pub const OSDI_VERSION_MAJOR: u32 = 0;
/// OSDI ABI minimum supported minor version constant.
pub const OSDI_VERSION_MINOR: u32 = 3;

// --- OSDI v0.3 / v0.4 C-ABI constants ---
const PARA_TY_MASK: u32 = 3;
const PARA_TY_REAL: u32 = 0;
const PARA_TY_INT: u32 = 1;
const PARA_KIND_MASK: u32 = 3 << 30;
const PARA_KIND_INST: u32 = 1 << 30;
const PARA_KIND_OPVAR: u32 = 2 << 30;

const ACCESS_FLAG_READ: u32 = 0;
const ACCESS_FLAG_SET: u32 = 1;
const ACCESS_FLAG_INSTANCE: u32 = 4;

const JACOBIAN_ENTRY_RESIST: u32 = 4;
const JACOBIAN_ENTRY_REACT: u32 = 8;

const CALC_RESIST_RESIDUAL: u32 = 1;
const CALC_REACT_RESIDUAL: u32 = 2;
const CALC_RESIST_JACOBIAN: u32 = 4;
const CALC_REACT_JACOBIAN: u32 = 8;
const CALC_NOISE: u32 = 16;
const ANALYSIS_NOISE: u32 = 1024;
const ANALYSIS_DC: u32 = 2048;
const ANALYSIS_AC: u32 = 4096;
const ANALYSIS_TRAN: u32 = 8192;
const ANALYSIS_IC: u32 = 16384;
const ANALYSIS_STATIC: u32 = 32768;
const EVAL_RET_FLAG_FATAL: u32 = 2;
const EVAL_RET_FLAG_FINISH: u32 = 4;
const EVAL_RET_FLAG_STOP: u32 = 8;
const INIT_ERR_OUT_OF_BOUNDS: u32 = 1;
const LINEARIZATION_VOLTAGE_DELTA: f64 = 1e-6;

// --- Exact #[repr(C)] OSDI v0.3 / v0.4 prefix ABI structs ---

#[repr(C)]
#[derive(Clone, Copy)]
struct OsdiNodePairC {
    node_1: u32,
    node_2: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct OsdiJacobianEntryC {
    nodes: OsdiNodePairC,
    react_ptr_off: u32,
    flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct OsdiNodeC {
    name: *const c_char,
    units: *const c_char,
    residual_units: *const c_char,
    resist_residual_off: u32,
    react_residual_off: u32,
    resist_limit_rhs_off: u32,
    react_limit_rhs_off: u32,
    is_flow: bool,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct OsdiParamOpvarC {
    name: *const *const c_char,
    num_alias: u32,
    description: *const c_char,
    units: *const c_char,
    flags: u32,
    len: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct OsdiNoiseSourceC {
    name: *const c_char,
    nodes: OsdiNodePairC,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct OsdiSimParasC {
    names: *const *const c_char,
    vals: *const f64,
    names_str: *const *const c_char,
    vals_str: *const *const c_char,
}

struct OsdiSimParams {
    names: [*const c_char; 4],
    values: [f64; 3],
    string_names: [*const c_char; 1],
}

impl OsdiSimParams {
    fn new(gmin: f64, nominal_gmin: f64, nominal_temp_c: f64) -> Self {
        Self {
            names: [
                c"gmin".as_ptr(),
                c"gdev".as_ptr(),
                c"tnom".as_ptr(),
                ptr::null(),
            ],
            values: [gmin, nominal_gmin, nominal_temp_c],
            string_names: [ptr::null()],
        }
    }

    fn as_abi(&self) -> OsdiSimParasC {
        OsdiSimParasC {
            names: self.names.as_ptr(),
            vals: self.values.as_ptr(),
            names_str: self.string_names.as_ptr(),
            vals_str: ptr::null(),
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct OsdiSimInfoC {
    paras: OsdiSimParasC,
    abstime: f64,
    prev_solve: *const f64,
    prev_state: *const f64,
    next_state: *mut f64,
    flags: u32,
}

#[repr(C)]
struct OsdiInitErrorC {
    code: u32,
    parameter_id: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct OsdiInitInfoC {
    flags: u32,
    num_errors: u32,
    errors: *mut OsdiInitErrorC,
}

impl OsdiInitInfoC {
    fn check(self, stage: &str, model: &OsdiDescriptor) -> SimResult<()> {
        if self.num_errors == 0
            && self.flags & (EVAL_RET_FLAG_FATAL | EVAL_RET_FLAG_FINISH | EVAL_RET_FLAG_STOP) == 0
        {
            return Ok(());
        }
        let mut errors = Vec::new();
        if !self.errors.is_null() {
            // SAFETY: OpenVAF returns a C-allocated array of `num_errors` init records.
            let data = unsafe { std::slice::from_raw_parts(self.errors, self.num_errors as usize) };
            for err in data {
                if err.code == INIT_ERR_OUT_OF_BOUNDS {
                    let name = model
                        .params
                        .get(err.parameter_id as usize)
                        .map(|p| p.name.as_str());
                    errors.push(format!(
                        "parameter `{}` is out of bounds",
                        name.unwrap_or("?")
                    ));
                } else {
                    errors.push(format!("error code {}", err.code));
                }
            }
            // SAFETY: the setup callback transfers ownership of its malloc/realloc buffer.
            unsafe { libc::free(self.errors.cast()) };
        }
        Err(SimError::OsdiError(format!(
            "{stage} for `{}` failed (flags {:#x}, {} errors): {}",
            model.name,
            self.flags,
            self.num_errors,
            errors.join(", ")
        )))
    }
}

impl Default for OsdiInitInfoC {
    fn default() -> Self {
        Self {
            flags: 0,
            num_errors: 0,
            errors: ptr::null_mut(),
        }
    }
}

type OsdiAccessFn =
    unsafe extern "C" fn(inst: *mut c_void, model: *mut c_void, id: u32, flags: u32) -> *mut c_void;
type OsdiSetupModelFn = unsafe extern "C" fn(
    handle: *mut c_void,
    model: *mut c_void,
    sim_params: *const OsdiSimParasC,
    res: *mut OsdiInitInfoC,
);
type OsdiSetupInstanceFn = unsafe extern "C" fn(
    handle: *mut c_void,
    inst: *mut c_void,
    model: *mut c_void,
    temperature: f64,
    num_terminals: u32,
    sim_params: *const OsdiSimParasC,
    res: *mut OsdiInitInfoC,
);
type OsdiEvalFn = unsafe extern "C" fn(
    handle: *mut c_void,
    inst: *mut c_void,
    model: *mut c_void,
    info: *mut OsdiSimInfoC,
) -> u32;
type OsdiLoadNoiseFn =
    unsafe extern "C" fn(inst: *mut c_void, model: *mut c_void, freq: f64, noise_dens: *mut f64);
type OsdiLoadResidualFn =
    unsafe extern "C" fn(inst: *mut c_void, model: *mut c_void, dst: *mut f64);
type OsdiLoadSpiceRhsDcFn = unsafe extern "C" fn(
    inst: *mut c_void,
    model: *mut c_void,
    dst: *mut f64,
    prev_solve: *const f64,
);
type OsdiLoadSpiceRhsTranFn = unsafe extern "C" fn(
    inst: *mut c_void,
    model: *mut c_void,
    dst: *mut f64,
    prev_solve: *const f64,
    alpha: f64,
);
type OsdiLoadJacResistFn = unsafe extern "C" fn(inst: *mut c_void, model: *mut c_void);
type OsdiLoadJacReactFn = unsafe extern "C" fn(inst: *mut c_void, model: *mut c_void, alpha: f64);

/// Exact prefix layout of `OsdiDescriptor` shared by OSDI v0.3 and OSDI v0.4 (240 bytes on 64-bit).
#[repr(C)]
struct OsdiDescriptorC {
    name: *const c_char,
    num_nodes: u32,
    num_terminals: u32,
    nodes: *const OsdiNodeC,
    num_jacobian_entries: u32,
    jacobian_entries: *const OsdiJacobianEntryC,
    num_collapsible: u32,
    collapsible: *const OsdiNodePairC,
    collapsed_offset: u32,
    noise_sources: *const OsdiNoiseSourceC,
    num_noise_src: u32,
    num_params: u32,
    num_instance_params: u32,
    num_opvars: u32,
    param_opvar: *const OsdiParamOpvarC,
    node_mapping_offset: u32,
    jacobian_ptr_resist_offset: u32,
    num_states: u32,
    state_idx_off: u32,
    bound_step_offset: u32,
    instance_size: u32,
    model_size: u32,
    access: OsdiAccessFn,
    setup_model: OsdiSetupModelFn,
    setup_instance: OsdiSetupInstanceFn,
    eval: OsdiEvalFn,
    load_noise: OsdiLoadNoiseFn,
    load_residual_resist: OsdiLoadResidualFn,
    load_residual_react: OsdiLoadResidualFn,
    load_limit_rhs_resist: OsdiLoadResidualFn,
    load_limit_rhs_react: OsdiLoadResidualFn,
    load_spice_rhs_dc: OsdiLoadSpiceRhsDcFn,
    load_spice_rhs_tran: OsdiLoadSpiceRhsTranFn,
    load_jacobian_resist: OsdiLoadJacResistFn,
    load_jacobian_react: OsdiLoadJacReactFn,
    load_jacobian_tran: OsdiLoadJacReactFn,
}

// Compile-time ABI sanity checks matching the verified OpenVAF v0.3/v0.4 64-bit layout.
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(std::mem::size_of::<OsdiNodeC>() == 48);
    assert!(std::mem::size_of::<OsdiJacobianEntryC>() == 16);
    assert!(std::mem::size_of::<OsdiParamOpvarC>() == 40);
    assert!(std::mem::size_of::<OsdiNoiseSourceC>() == 16);
    assert!(std::mem::size_of::<OsdiDescriptorC>() == 240);
};

/// Safe no-op logging callback installed into `osdi_log` when loading an OpenVAF library.
extern "C" fn osdi_log_sink(_handle: *mut c_void, _msg: *const c_char, _lvl: u32) {}

unsafe fn cstr_to_string(p: *const c_char) -> String {
    if p.is_null() {
        String::new()
    } else {
        // SAFETY: caller guarantees `p` is a valid NUL-terminated C string from the OSDI table.
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }
}

/// Parameter / operating-point variable metadata in an OSDI descriptor.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OsdiParamDescriptor {
    pub name: String,
    pub aliases: Vec<String>,
    pub description: String,
    pub default_value: f64,
    pub is_instance_param: bool,
}

/// Terminal / internal node metadata in an OSDI descriptor.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OsdiNodeDescriptor {
    pub name: String,
    pub units: String,
    pub residual_units: String,
    pub is_internal: bool,
}

/// High-level safe Rust representation of an OpenVAF OSDI device descriptor.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OsdiDescriptor {
    pub name: String,
    pub version_major: u32,
    pub version_minor: u32,
    pub nodes: Vec<OsdiNodeDescriptor>,
    pub params: Vec<OsdiParamDescriptor>,
    pub jacobian_entries: Vec<(usize, usize)>,
}

impl OsdiDescriptor {
    /// Returns a built-in OSDI v0.3 descriptor for the industry-standard BSIM4v4.8 compact model.
    pub fn builtin_bsim4() -> Self {
        Self {
            name: "bsim4v48".to_string(),
            version_major: OSDI_VERSION_MAJOR,
            version_minor: OSDI_VERSION_MINOR,
            nodes: vec![
                OsdiNodeDescriptor {
                    name: "d".to_string(),
                    units: "V".to_string(),
                    residual_units: "A".to_string(),
                    is_internal: false,
                },
                OsdiNodeDescriptor {
                    name: "g".to_string(),
                    units: "V".to_string(),
                    residual_units: "A".to_string(),
                    is_internal: false,
                },
                OsdiNodeDescriptor {
                    name: "s".to_string(),
                    units: "V".to_string(),
                    residual_units: "A".to_string(),
                    is_internal: false,
                },
                OsdiNodeDescriptor {
                    name: "b".to_string(),
                    units: "V".to_string(),
                    residual_units: "A".to_string(),
                    is_internal: false,
                },
                OsdiNodeDescriptor {
                    name: "di".to_string(),
                    units: "V".to_string(),
                    residual_units: "A".to_string(),
                    is_internal: true,
                },
                OsdiNodeDescriptor {
                    name: "si".to_string(),
                    units: "V".to_string(),
                    residual_units: "A".to_string(),
                    is_internal: true,
                },
            ],
            params: vec![
                OsdiParamDescriptor {
                    name: "w".to_string(),
                    aliases: vec!["width".to_string()],
                    description: "Channel width (m)".to_string(),
                    default_value: 1e-6,
                    is_instance_param: true,
                },
                OsdiParamDescriptor {
                    name: "l".to_string(),
                    aliases: vec!["length".to_string()],
                    description: "Channel length (m)".to_string(),
                    default_value: 45e-9,
                    is_instance_param: true,
                },
                OsdiParamDescriptor {
                    name: "nf".to_string(),
                    aliases: vec![],
                    description: "Number of fingers".to_string(),
                    default_value: 1.0,
                    is_instance_param: true,
                },
                OsdiParamDescriptor {
                    name: "vth0".to_string(),
                    aliases: vec!["vto".to_string()],
                    description: "Long-channel threshold voltage at Vbs=0 (V)".to_string(),
                    default_value: 0.35,
                    is_instance_param: false,
                },
                OsdiParamDescriptor {
                    name: "u0".to_string(),
                    aliases: vec![],
                    description: "Low-field mobility (m^2/V-s)".to_string(),
                    default_value: 0.045,
                    is_instance_param: false,
                },
                OsdiParamDescriptor {
                    name: "vsat".to_string(),
                    aliases: vec![],
                    description: "Saturation velocity (m/s)".to_string(),
                    default_value: 1.5e5,
                    is_instance_param: false,
                },
            ],
            jacobian_entries: vec![
                (0, 0),
                (0, 1),
                (0, 2),
                (0, 3),
                (1, 1),
                (2, 0),
                (2, 1),
                (2, 2),
                (2, 3),
                (3, 3),
            ],
        }
    }

    /// Returns a built-in OSDI v0.3 descriptor for the FinFET BSIM-CMG compact model.
    pub fn builtin_bsim_cmg() -> Self {
        Self {
            name: "bsimcmg_111".to_string(),
            version_major: OSDI_VERSION_MAJOR,
            version_minor: OSDI_VERSION_MINOR,
            nodes: vec![
                OsdiNodeDescriptor {
                    name: "d".to_string(),
                    units: "V".to_string(),
                    residual_units: "A".to_string(),
                    is_internal: false,
                },
                OsdiNodeDescriptor {
                    name: "g".to_string(),
                    units: "V".to_string(),
                    residual_units: "A".to_string(),
                    is_internal: false,
                },
                OsdiNodeDescriptor {
                    name: "s".to_string(),
                    units: "V".to_string(),
                    residual_units: "A".to_string(),
                    is_internal: false,
                },
                OsdiNodeDescriptor {
                    name: "e".to_string(),
                    units: "V".to_string(),
                    residual_units: "A".to_string(),
                    is_internal: false,
                },
            ],
            params: vec![
                OsdiParamDescriptor {
                    name: "nfin".to_string(),
                    aliases: vec![],
                    description: "Number of fins".to_string(),
                    default_value: 4.0,
                    is_instance_param: true,
                },
                OsdiParamDescriptor {
                    name: "l".to_string(),
                    aliases: vec![],
                    description: "Gate length (m)".to_string(),
                    default_value: 7e-9,
                    is_instance_param: true,
                },
                OsdiParamDescriptor {
                    name: "tfin".to_string(),
                    aliases: vec![],
                    description: "Fin thickness (m)".to_string(),
                    default_value: 6e-9,
                    is_instance_param: false,
                },
                OsdiParamDescriptor {
                    name: "hfin".to_string(),
                    aliases: vec![],
                    description: "Fin height (m)".to_string(),
                    default_value: 32e-9,
                    is_instance_param: false,
                },
            ],
            jacobian_entries: vec![(0, 0), (0, 1), (0, 2), (2, 0), (2, 1), (2, 2)],
        }
    }
}

/// Evaluable high-level OSDI model instance wrapper (used by metadata/API callers).
#[derive(Clone, Debug)]
pub struct OsdiModelInstance {
    pub descriptor: OsdiDescriptor,
    pub param_values: Vec<f64>,
}

impl OsdiModelInstance {
    pub fn new(descriptor: OsdiDescriptor) -> Self {
        let param_values = descriptor.params.iter().map(|p| p.default_value).collect();
        Self {
            descriptor,
            param_values,
        }
    }

    pub fn set_param(&mut self, name: &str, value: f64) -> SimResult<()> {
        for (i, p) in self.descriptor.params.iter().enumerate() {
            if p.name.eq_ignore_ascii_case(name)
                || p.aliases.iter().any(|a| a.eq_ignore_ascii_case(name))
            {
                self.param_values[i] = value;
                return Ok(());
            }
        }
        Err(SimError::OsdiError(format!(
            "Parameter `{name}` not found in OSDI model `{}`",
            self.descriptor.name
        )))
    }

    /// Evaluates drain current $I_D$ and small-signal conductances $(g_m, g_{ds})$ for
    /// a 4-terminal velocity-saturated short-channel compact model instance.
    pub fn evaluate_compact(&self, v_gs: f64, v_ds: f64) -> (f64, f64, f64) {
        let w = self.param_values.first().copied().unwrap_or(1e-6);
        let l = self.param_values.get(1).copied().unwrap_or(45e-9);
        let vth0 = self.param_values.get(3).copied().unwrap_or(0.35);
        let u0 = self.param_values.get(4).copied().unwrap_or(0.045);
        let cox = 0.025;

        let vt = 0.025851997;
        let n_sub = 1.25;
        let v_gst_eff = (2.0 * n_sub * vt)
            * (1.0
                + ((v_gs - vth0) / (2.0 * n_sub * vt))
                    .clamp(-40.0, 40.0)
                    .exp())
            .ln();
        let esat_l = 1.5;
        let v_dsat = (v_gst_eff * esat_l) / (v_gst_eff + esat_l);
        let v_dseff = v_dsat * (1.0 - (1.0 + (v_ds / v_dsat.max(1e-6)).powi(4)).powf(-0.25));
        let beta = u0 * cox * (w / l);
        let clm = 1.0 + 0.05 * (v_ds - v_dseff).max(0.0);
        let i_d = beta * (v_gst_eff - 0.5 * v_dseff) * v_dseff * clm;

        let eps = 1e-6;
        let v_gst_p = (2.0 * n_sub * vt)
            * (1.0
                + ((v_gs + eps - vth0) / (2.0 * n_sub * vt))
                    .clamp(-40.0, 40.0)
                    .exp())
            .ln();
        let i_d_vgs_p = beta * (v_gst_p - 0.5 * v_dseff) * v_dseff * clm;
        let gm = (i_d_vgs_p - i_d) / eps;

        let v_dseff_p =
            v_dsat * (1.0 - (1.0 + ((v_ds + eps) / v_dsat.max(1e-6)).powi(4)).powf(-0.25));
        let clm_p = 1.0 + 0.05 * (v_ds + eps - v_dseff_p).max(0.0);
        let i_d_vds_p = beta * (v_gst_eff - 0.5 * v_dseff_p) * v_dseff_p * clm_p;
        let gds = (i_d_vds_p - i_d) / eps + 1e-12;

        (i_d, gm, gds)
    }
}

// =================================================================================================
// Live OpenVAF OSDI v0.3 / v0.4 Shared Library Runtime
// =================================================================================================

/// Parsed parameter lookup metadata for a loaded OSDI C descriptor.
#[derive(Clone, Debug)]
struct OsdiParamInfo {
    id: u32,
    ty: u32,
    is_instance: bool,
}

/// One live descriptor exported by a loaded `.osdi` binary.
struct RawDescriptorEntry {
    ptr: *const OsdiDescriptorC,
    meta: OsdiDescriptor,
    num_terminals: usize,
    num_nodes: usize,
    has_react: bool,
    param_lookup: FxHashMap<String, OsdiParamInfo>,
    noise_pairs: Vec<(usize, usize)>,
}

// SAFETY: `RawDescriptorEntry::ptr` points into the static read-only data segment of the loaded
// `libloading::Library`, which is kept alive for the entire lifetime of `OsdiLoadedLibrary`.
unsafe impl Send for RawDescriptorEntry {}
unsafe impl Sync for RawDescriptorEntry {}

/// A loaded OpenVAF `.osdi` shared library with verified v0.3/v0.4 descriptor tables.
pub struct OsdiLoadedLibrary {
    _lib: Library,
    version_major: u32,
    version_minor: u32,
    entries: Vec<RawDescriptorEntry>,
}

impl std::fmt::Debug for OsdiLoadedLibrary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<&str> = self.entries.iter().map(|e| e.meta.name.as_str()).collect();
        f.debug_struct("OsdiLoadedLibrary")
            .field("version", &(self.version_major, self.version_minor))
            .field("models", &names)
            .finish()
    }
}

impl OsdiLoadedLibrary {
    /// Loads a compiled OpenVAF `.osdi` shared library (`OSDI v0.3`, `v0.4`, or `v0.5`).
    pub fn load(path: impl AsRef<Path>) -> SimResult<Arc<Self>> {
        let p = path.as_ref();
        let canonical = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        // A DSO's logging hook is writable global state. Initialize it once
        // while any runtime device still holds this canonical library.
        static LOADED: OnceLock<Mutex<FxHashMap<PathBuf, Weak<OsdiLoadedLibrary>>>> =
            OnceLock::new();
        let mut loaded = LOADED
            .get_or_init(Mutex::default)
            .lock()
            .map_err(|_| SimError::OsdiError("OSDI library registry is poisoned".into()))?;
        loaded.retain(|_, lib| lib.strong_count() > 0);
        if let Some(lib) = loaded.get(&canonical).and_then(Weak::upgrade) {
            return Ok(lib);
        }
        let lib = Self::load_canonical(&canonical)?;
        loaded.insert(canonical, Arc::downgrade(&lib));
        Ok(lib)
    }

    fn load_canonical(p: &Path) -> SimResult<Arc<Self>> {
        // SAFETY: loading a user-specified OSDI shared library via `dlopen`.
        let lib = unsafe { Library::new(p) }.map_err(|e| {
            SimError::OsdiError(format!(
                "Failed to load OSDI shared library `{}`: {e}",
                p.display()
            ))
        })?;

        // Read ABI version (OpenVAF emits `OSDI_VERSION_MAJOR`/`MINOR`; older builds used `_CURR`).
        // SAFETY: these symbols are `uint32_t` globals defined by the OSDI specification.
        let (maj, min) = unsafe {
            let maj_sym: libloading::Symbol<'_, *const u32> = lib
                .get(b"OSDI_VERSION_MAJOR\0")
                .or_else(|_| lib.get(b"OSDI_VERSION_MAJOR_CURR\0"))
                .map_err(|e| {
                    SimError::OsdiError(format!("Missing OSDI_VERSION_MAJOR symbol: {e}"))
                })?;
            let min_sym: libloading::Symbol<'_, *const u32> = lib
                .get(b"OSDI_VERSION_MINOR\0")
                .or_else(|_| lib.get(b"OSDI_VERSION_MINOR_CURR\0"))
                .map_err(|e| {
                    SimError::OsdiError(format!("Missing OSDI_VERSION_MINOR symbol: {e}"))
                })?;
            (**maj_sym, **min_sym)
        };

        if maj != OSDI_VERSION_MAJOR || !(3..=5).contains(&min) {
            return Err(SimError::OsdiError(format!(
                "Incompatible OSDI ABI version {maj}.{min} in `{}` (supported: 0.3..=0.5)",
                p.display()
            )));
        }

        // Install a safe `osdi_log` callback if the shared library exports the hook pointer.
        // SAFETY: `osdi_log` is a mutable function pointer global in OSDI shared libraries.
        unsafe {
            if let Ok(log_sym) = lib.get::<*mut usize>(b"osdi_log\0") {
                **log_sym = osdi_log_sink as *const () as usize;
            }
        }

        // Read descriptor count, base address, and element stride.
        // SAFETY: `OSDI_NUM_DESCRIPTORS`, `OSDI_DESCRIPTORS`, and optional `OSDI_DESCRIPTOR_SIZE`
        // are static globals exported by every OSDI 0.3/0.4 binary.
        let (num_desc, base_ptr, stride) = unsafe {
            let num_sym: libloading::Symbol<'_, *const u32> =
                lib.get(b"OSDI_NUM_DESCRIPTORS\0").map_err(|e| {
                    SimError::OsdiError(format!("Missing OSDI_NUM_DESCRIPTORS symbol: {e}"))
                })?;
            let desc_sym: libloading::Symbol<'_, *const u8> =
                lib.get(b"OSDI_DESCRIPTORS\0").map_err(|e| {
                    SimError::OsdiError(format!("Missing OSDI_DESCRIPTORS symbol: {e}"))
                })?;
            let stride = match lib.get::<*const u32>(b"OSDI_DESCRIPTOR_SIZE\0") {
                Ok(sz_sym) => (**sz_sym) as usize,
                Err(_) => std::mem::size_of::<OsdiDescriptorC>(),
            };
            if stride < std::mem::size_of::<OsdiDescriptorC>() {
                return Err(SimError::OsdiError(format!(
                    "OSDI_DESCRIPTOR_SIZE={stride} is smaller than v0.3 prefix ({})",
                    std::mem::size_of::<OsdiDescriptorC>()
                )));
            }
            (**num_sym as usize, *desc_sym, stride)
        };

        let mut entries = Vec::with_capacity(num_desc);
        for idx in 0..num_desc {
            // SAFETY: `idx < num_desc`, advancing by `stride` bytes lands on descriptor `idx`.
            let desc_ptr = unsafe { base_ptr.add(idx * stride) as *const OsdiDescriptorC };
            // SAFETY: `desc_ptr` points to a valid `OsdiDescriptorC` prefix inside the loaded library.
            let desc = unsafe { &*desc_ptr };
            let name = unsafe { cstr_to_string(desc.name) };
            let num_nodes = desc.num_nodes as usize;
            let num_terminals = desc.num_terminals as usize;

            let mut nodes = Vec::with_capacity(num_nodes);
            for ni in 0..num_nodes {
                // SAFETY: `desc.nodes` has `num_nodes` elements.
                let nc = unsafe { &*desc.nodes.add(ni) };
                nodes.push(OsdiNodeDescriptor {
                    name: unsafe { cstr_to_string(nc.name) },
                    units: unsafe { cstr_to_string(nc.units) },
                    residual_units: unsafe { cstr_to_string(nc.residual_units) },
                    is_internal: ni >= num_terminals,
                });
            }

            let num_jac = desc.num_jacobian_entries as usize;
            let mut jacobian_entries = Vec::with_capacity(num_jac);
            let mut has_react = false;
            for ji in 0..num_jac {
                // SAFETY: `desc.jacobian_entries` has `num_jac` elements.
                let je = unsafe { &*desc.jacobian_entries.add(ji) };
                jacobian_entries.push((je.nodes.node_1 as usize, je.nodes.node_2 as usize));
                if (je.flags & JACOBIAN_ENTRY_REACT) != 0 && je.react_ptr_off != u32::MAX {
                    has_react = true;
                }
            }

            let total_params = desc.num_params as usize;
            let mut params = Vec::with_capacity(total_params);
            let mut param_lookup = FxHashMap::default();
            for pi in 0..total_params {
                // SAFETY: `desc.param_opvar` has `num_params + num_opvars` elements.
                let po = unsafe { &*desc.param_opvar.add(pi) };
                let kind = po.flags & PARA_KIND_MASK;
                if kind == PARA_KIND_OPVAR {
                    continue;
                }
                let is_instance = kind == PARA_KIND_INST;
                let ty = po.flags & PARA_TY_MASK;
                let primary = if po.name.is_null() {
                    String::new()
                } else {
                    // SAFETY: `po.name` points to `1 + num_alias` C string pointers.
                    unsafe { cstr_to_string(*po.name) }
                };
                let mut aliases = Vec::with_capacity(po.num_alias as usize);
                for ai in 0..po.num_alias as usize {
                    // SAFETY: `ai + 1 <= po.num_alias`.
                    let alias = unsafe { cstr_to_string(*po.name.add(ai + 1)) };
                    if !alias.is_empty() {
                        param_lookup.insert(
                            alias.to_ascii_lowercase(),
                            OsdiParamInfo {
                                id: pi as u32,
                                ty,
                                is_instance,
                            },
                        );
                        aliases.push(alias);
                    }
                }
                if !primary.is_empty() {
                    param_lookup.insert(
                        primary.to_ascii_lowercase(),
                        OsdiParamInfo {
                            id: pi as u32,
                            ty,
                            is_instance,
                        },
                    );
                }
                params.push(OsdiParamDescriptor {
                    name: primary,
                    aliases,
                    description: unsafe { cstr_to_string(po.description) },
                    default_value: 0.0,
                    is_instance_param: is_instance,
                });
            }

            let num_noise = desc.num_noise_src as usize;
            let mut noise_pairs = Vec::with_capacity(num_noise);
            if !desc.noise_sources.is_null() {
                for ni in 0..num_noise {
                    // SAFETY: `desc.noise_sources` has `num_noise` elements.
                    let ns = unsafe { &*desc.noise_sources.add(ni) };
                    noise_pairs.push((ns.nodes.node_1 as usize, ns.nodes.node_2 as usize));
                }
            }

            entries.push(RawDescriptorEntry {
                ptr: desc_ptr,
                meta: OsdiDescriptor {
                    name,
                    version_major: maj,
                    version_minor: min,
                    nodes,
                    params,
                    jacobian_entries,
                },
                num_terminals,
                num_nodes,
                has_react,
                param_lookup,
                noise_pairs,
            });
        }

        Ok(Arc::new(Self {
            _lib: lib,
            version_major: maj,
            version_minor: min,
            entries,
        }))
    }

    /// Returns all parsed descriptors exported by this shared library.
    pub fn descriptors(&self) -> Vec<OsdiDescriptor> {
        self.entries.iter().map(|e| e.meta.clone()).collect()
    }

    /// Finds the index of a descriptor by Verilog-A module name (case-insensitive).
    pub fn find_descriptor(&self, module_name: &str) -> Option<usize> {
        self.entries
            .iter()
            .position(|e| e.meta.name.eq_ignore_ascii_case(module_name))
    }

    /// Returns the required terminal count for descriptor `desc_idx`.
    pub fn num_terminals(&self, desc_idx: usize) -> usize {
        self.entries[desc_idx].num_terminals
    }

    /// Returns the total node count (terminals + internal) for descriptor `desc_idx`.
    pub fn num_nodes(&self, desc_idx: usize) -> usize {
        self.entries[desc_idx].num_nodes
    }

    /// Returns the name of node `node_idx` in descriptor `desc_idx`.
    pub fn node_name(&self, desc_idx: usize, node_idx: usize) -> &str {
        &self.entries[desc_idx].meta.nodes[node_idx].name
    }
}

/// Prepared, initialized OSDI device instance ready for DC, transient, AC, and noise evaluation.
pub struct OsdiRuntimeDevice {
    pub name: String,
    pub model_name: String,
    lib: Arc<OsdiLoadedLibrary>,
    desc_idx: usize,
    gmin: f64,
    nominal_gmin: f64,
    nominal_temp_c: f64,
    temp_kelvin: f64,
    time_invariant: bool,
    linearization_group: Option<usize>,
    /// 8-byte-aligned backing storage for OSDI `model_data`.
    model_data: Vec<u64>,
    /// 8-byte-aligned backing storage for OSDI `inst_data`.
    inst_data: Vec<u64>,
    /// MNA 1-based node id (`0` = ground) for each OSDI node `0..num_nodes` (after collapsing).
    pub node_mna: Vec<usize>,
    /// Jacobian `(node_1, node_2)` pairs (in local OSDI node indices `0..num_nodes`).
    pub jac_nodes: Vec<(usize, usize)>,
    /// `cond_buf` slot index for each Jacobian entry (or `u32::MAX` if ground-pinned).
    pub jac_cond_idx: Vec<u32>,
    /// `rhs_buf` slot index for each OSDI node `0..num_nodes` (or `u32::MAX` if ground).
    pub node_rhs_idx: Vec<u32>,
    /// Local voltage scratch `[0.0, v(node_0), ..., v(node_{n-1})]`.
    v_local: Vec<f64>,
    /// Local DC SPICE RHS scratch (`len = num_nodes + 1`).
    rhs_local: Vec<f64>,
    /// Local reactive charge scratch (`len = num_nodes + 1`).
    q_local: Vec<f64>,
    /// Reactive Jacobian times `v_local`, before applying the integration coefficient.
    rhs_reactive: Vec<f64>,
    /// Charge at the converged candidate, used by LTE and the accepted history.
    q_sample: Vec<f64>,
    /// Trial displacement from the local linearization point.
    delta_v: Vec<f64>,
    /// Time of the charge sample in `q_local` at `v_local`.
    charge_time: Option<f64>,
    reactive_linearization: bool,
    /// OSDI callbacks use pointers to these cells. The boxed storage stays fixed
    /// when the instance moves, and each instance owns its own cells.
    jac_r: Box<[Cell<f64>]>,
    jac_c: Box<[Cell<f64>]>,
    /// Optional OSDI state scratch vectors (when `num_states > 0`).
    prev_state: Vec<f64>,
    next_state: Vec<f64>,
    /// Last accepted transient state snapshot for clean tentative-step rollback.
    committed_prev_state: Vec<f64>,
    /// Last accepted `inst_data` snapshot (rebound on restore) for rollback-safe OSDI evaluation.
    committed_inst_data: Vec<u64>,
    /// Per-node charge integration histories (for transient reactive contributions).
    pub charges: Vec<ChargeState>,
    /// Last evaluated diagonal capacitance estimate per node (for LTE step control).
    last_c_diag: Vec<f64>,
    /// Whether this descriptor contains reactive (charge/capacitance) Jacobian entries.
    pub has_react: bool,
}

impl std::fmt::Debug for OsdiRuntimeDevice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OsdiRuntimeDevice")
            .field("name", &self.name)
            .field("model_name", &self.model_name)
            .field("num_nodes", &self.node_mna.len())
            .field("has_react", &self.has_react)
            .finish()
    }
}

impl Clone for OsdiRuntimeDevice {
    fn clone(&self) -> Self {
        let mut cloned = Self {
            name: self.name.clone(),
            model_name: self.model_name.clone(),
            lib: Arc::clone(&self.lib),
            desc_idx: self.desc_idx,
            gmin: self.gmin,
            nominal_gmin: self.nominal_gmin,
            nominal_temp_c: self.nominal_temp_c,
            temp_kelvin: self.temp_kelvin,
            time_invariant: self.time_invariant,
            linearization_group: self.linearization_group,
            model_data: self.model_data.clone(),
            inst_data: self.inst_data.clone(),
            node_mna: self.node_mna.clone(),
            jac_nodes: self.jac_nodes.clone(),
            jac_cond_idx: self.jac_cond_idx.clone(),
            node_rhs_idx: self.node_rhs_idx.clone(),
            v_local: self.v_local.clone(),
            rhs_local: self.rhs_local.clone(),
            q_local: self.q_local.clone(),
            rhs_reactive: self.rhs_reactive.clone(),
            q_sample: self.q_sample.clone(),
            delta_v: self.delta_v.clone(),
            charge_time: self.charge_time,
            reactive_linearization: self.reactive_linearization,
            jac_r: self.jac_r.clone(),
            jac_c: self.jac_c.clone(),
            prev_state: self.prev_state.clone(),
            next_state: self.next_state.clone(),
            committed_prev_state: self.committed_prev_state.clone(),
            committed_inst_data: self.committed_inst_data.clone(),
            charges: self.charges.clone(),
            last_c_diag: self.last_c_diag.clone(),
            has_react: self.has_react,
        };
        cloned.rebind_jacobian_ptrs();
        cloned
    }
}

// SAFETY: the ABI and the Cell-backed Jacobian accumulators are writable only
// through methods taking &mut self. Shared access can read or clone them, and
// cloning binds the new instance's callbacks to its own private allocation.
unsafe impl Sync for OsdiRuntimeDevice {}

impl OsdiRuntimeDevice {
    /// Instantiates and initializes a live OpenVAF OSDI device, resolving collapsible internal
    /// nodes and calling `setup_model` + `setup_instance`.
    ///
    /// `alloc_internal` is called for each non-collapsed internal node to allocate a new 1-based
    /// circuit node id.
    #[allow(clippy::too_many_arguments)]
    pub fn instantiate(
        name: String,
        model_name: String,
        lib: Arc<OsdiLoadedLibrary>,
        desc_idx: usize,
        external_nodes: &[usize],
        model_params: &FxHashMap<String, f64>,
        inst_params: &FxHashMap<String, f64>,
        m_mult: f64,
        temp_kelvin: f64,
        alloc_internal: impl FnMut(&str) -> usize,
    ) -> SimResult<Self> {
        Self::instantiate_with_sim_params(
            name,
            model_name,
            lib,
            desc_idx,
            external_nodes,
            model_params,
            inst_params,
            m_mult,
            temp_kelvin,
            1e-12,
            crate::temperature::DEFAULT_TEMP_C,
            alloc_internal,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn instantiate_with_sim_params(
        name: String,
        model_name: String,
        lib: Arc<OsdiLoadedLibrary>,
        desc_idx: usize,
        external_nodes: &[usize],
        model_params: &FxHashMap<String, f64>,
        inst_params: &FxHashMap<String, f64>,
        m_mult: f64,
        temp_kelvin: f64,
        nominal_gmin: f64,
        nominal_temp_c: f64,
        mut alloc_internal: impl FnMut(&str) -> usize,
    ) -> SimResult<Self> {
        let entry = &lib.entries[desc_idx];
        if external_nodes.len() != entry.num_terminals {
            return Err(SimError::OsdiError(format!(
                "OSDI device `{name}` (model `{}`): expected {} terminals, got {}",
                entry.meta.name,
                entry.num_terminals,
                external_nodes.len()
            )));
        }

        // SAFETY: `entry.ptr` is valid for the lifetime of `lib`.
        let desc = unsafe { &*entry.ptr };

        let model_words = (desc.model_size as usize).div_ceil(8).max(1);
        let inst_words = (desc.instance_size as usize).div_ceil(8).max(1);
        let mut model_data = vec![0u64; model_words];
        let mut inst_data = vec![0u64; inst_words];
        let model_ptr = model_data.as_mut_ptr() as *mut c_void;
        let inst_ptr = inst_data.as_mut_ptr() as *mut c_void;

        // 1. Set model parameters before `setup_model`.
        for (k, &v) in model_params {
            if let Some(pinfo) = entry.param_lookup.get(&k.to_ascii_lowercase()) {
                if !pinfo.is_instance {
                    // SAFETY: `model_ptr` is properly sized & aligned; `pinfo.id` came from `desc`.
                    unsafe {
                        let slot =
                            (desc.access)(ptr::null_mut(), model_ptr, pinfo.id, ACCESS_FLAG_SET);
                        write_osdi_param(slot, pinfo.ty, v);
                    }
                }
            }
        }

        // 2. Call `setup_model`.
        let sim_params = OsdiSimParams::new(nominal_gmin, nominal_gmin, nominal_temp_c);
        let sim_paras = sim_params.as_abi();
        let mut init_info = OsdiInitInfoC::default();
        // SAFETY: `model_ptr` is zero-initialized and sized to `desc.model_size`.
        unsafe {
            (desc.setup_model)(ptr::null_mut(), model_ptr, &sim_paras, &mut init_info);
        }
        init_info.check(&format!("setup_model `{model_name}`"), &entry.meta)?;

        // 3. Set instance parameters (plus `$mfactor` if `m != 1.0`, and any dual model/inst params).
        if (m_mult - 1.0).abs() > 0.0 {
            if let Some(pinfo) = entry.param_lookup.get("$mfactor") {
                // SAFETY: valid inst/model pointers and parameter id.
                unsafe {
                    let slot = (desc.access)(
                        inst_ptr,
                        model_ptr,
                        pinfo.id,
                        ACCESS_FLAG_SET | ACCESS_FLAG_INSTANCE,
                    );
                    write_osdi_param(slot, pinfo.ty, m_mult);
                }
            }
        }
        for (k, &v) in inst_params {
            if let Some(pinfo) = entry.param_lookup.get(&k.to_ascii_lowercase()) {
                // SAFETY: valid inst/model pointers and parameter id.
                unsafe {
                    let slot = (desc.access)(
                        inst_ptr,
                        model_ptr,
                        pinfo.id,
                        ACCESS_FLAG_SET | ACCESS_FLAG_INSTANCE,
                    );
                    if !slot.is_null() {
                        write_osdi_param(slot, pinfo.ty, v);
                    } else if !pinfo.is_instance {
                        let mslot =
                            (desc.access)(ptr::null_mut(), model_ptr, pinfo.id, ACCESS_FLAG_SET);
                        write_osdi_param(mslot, pinfo.ty, v);
                    }
                }
            }
        }

        // 4. Call `setup_instance`.
        let mut inst_init_info = OsdiInitInfoC::default();
        // SAFETY: `inst_ptr` and `model_ptr` are valid and properly aligned.
        unsafe {
            (desc.setup_instance)(
                ptr::null_mut(),
                inst_ptr,
                model_ptr,
                temp_kelvin,
                entry.num_terminals as u32,
                &sim_paras,
                &mut inst_init_info,
            );
        }
        inst_init_info.check(&format!("setup_instance `{name}`"), &entry.meta)?;

        // 5. Resolve collapsible internal nodes via union-find.
        let num_nodes = entry.num_nodes;
        let mut parent: Vec<usize> = (0..num_nodes).collect();
        let mut collapsed_to_gnd = vec![false; num_nodes];
        let find = |parent: &mut [usize], mut x: usize| -> usize {
            while parent[x] != x {
                parent[x] = parent[parent[x]];
                x = parent[x];
            }
            x
        };
        if desc.num_collapsible > 0 && !desc.collapsible.is_null() {
            let inst_bytes = inst_data.as_ptr() as *const u8;
            for ci in 0..desc.num_collapsible as usize {
                let flag_off = desc.collapsed_offset as usize + ci;
                if flag_off < desc.instance_size as usize {
                    // SAFETY: `flag_off < instance_size` and `ci < num_collapsible`.
                    let is_col = unsafe { *inst_bytes.add(flag_off) } != 0;
                    if is_col {
                        let pair = unsafe { *desc.collapsible.add(ci) };
                        let n1 = pair.node_1 as usize;
                        let n2 = pair.node_2 as usize;
                        if n2 == u32::MAX as usize && n1 < num_nodes {
                            let r1 = find(&mut parent, n1);
                            collapsed_to_gnd[r1] = true;
                        } else if n1 < num_nodes && n2 < num_nodes {
                            let r1 = find(&mut parent, n1);
                            let r2 = find(&mut parent, n2);
                            // Prefer keeping the lower-indexed node (external terminals are 0..num_terminals).
                            if r1 < r2 {
                                parent[r2] = r1;
                                collapsed_to_gnd[r1] |= collapsed_to_gnd[r2];
                            } else if r2 < r1 {
                                parent[r1] = r2;
                                collapsed_to_gnd[r2] |= collapsed_to_gnd[r1];
                            }
                        }
                    }
                }
            }
        }

        // Map every OSDI node `0..num_nodes` to its 1-based circuit MNA node id (`0` = ground).
        let mut root_mna: Vec<Option<usize>> = vec![None; num_nodes];
        for (ti, &mna) in external_nodes.iter().enumerate() {
            let r = find(&mut parent, ti);
            root_mna[r] = Some(mna);
        }
        let mut node_mna = vec![0usize; num_nodes];
        for ni in 0..num_nodes {
            let r = find(&mut parent, ni);
            if collapsed_to_gnd[r] {
                node_mna[ni] = 0;
            } else if let Some(mna) = root_mna[r] {
                node_mna[ni] = mna;
            } else {
                let intern = alloc_internal(&entry.meta.nodes[ni].name);
                root_mna[r] = Some(intern);
                node_mna[ni] = intern;
            }
        }

        // 6. Write `node_mapping` into `inst_data`: OSDI node `i` maps to local scratch index `i + 1`
        // (index `0` is permanently `0.0` ground).
        let nmap_off = desc.node_mapping_offset as usize;
        if nmap_off + num_nodes * 4 <= desc.instance_size as usize {
            let inst_bytes = inst_data.as_mut_ptr() as *mut u8;
            for (ni, &mna) in node_mna.iter().enumerate().take(num_nodes) {
                let val: u32 = if mna == 0 { 0 } else { (ni + 1) as u32 };
                // SAFETY: bounds checked above; `write_unaligned` is safe for any byte offset.
                unsafe {
                    ptr::write_unaligned(inst_bytes.add(nmap_off + ni * 4) as *mut u32, val);
                }
            }
        }

        // Initialize `state_idx` array if the model uses OSDI limiter states (`num_states > 0`).
        let num_states = desc.num_states as usize;
        if num_states > 0 {
            let soff = desc.state_idx_off as usize;
            if soff + num_states * 4 <= desc.instance_size as usize {
                let inst_bytes = inst_data.as_mut_ptr() as *mut u8;
                for si in 0..num_states {
                    // SAFETY: bounds checked above.
                    unsafe {
                        ptr::write_unaligned(inst_bytes.add(soff + si * 4) as *mut u32, si as u32);
                    }
                }
            }
        }

        let num_jac = entry.meta.jacobian_entries.len();
        let mut dev = Self {
            name,
            model_name,
            lib: Arc::clone(&lib),
            desc_idx,
            gmin: nominal_gmin,
            nominal_gmin,
            nominal_temp_c,
            temp_kelvin,
            time_invariant: false,
            linearization_group: None,
            model_data,
            inst_data,
            node_mna,
            jac_nodes: entry.meta.jacobian_entries.clone(),
            jac_cond_idx: vec![u32::MAX; num_jac],
            node_rhs_idx: vec![u32::MAX; num_nodes],
            v_local: vec![0.0; num_nodes + 1],
            rhs_local: vec![0.0; num_nodes + 1],
            q_local: vec![0.0; num_nodes + 1],
            rhs_reactive: vec![0.0; num_nodes + 1],
            q_sample: vec![0.0; num_nodes + 1],
            delta_v: vec![0.0; num_nodes + 1],
            charge_time: None,
            reactive_linearization: false,
            jac_r: vec![Cell::new(0.0); num_jac].into_boxed_slice(),
            jac_c: vec![Cell::new(0.0); num_jac].into_boxed_slice(),
            prev_state: vec![0.0; num_states],
            next_state: vec![0.0; num_states],
            committed_prev_state: vec![0.0; num_states],
            committed_inst_data: vec![0u64; inst_words],
            charges: vec![ChargeState::default(); num_nodes],
            last_c_diag: vec![0.0; num_nodes],
            has_react: entry.has_react,
        };
        dev.rebind_node_and_state_mapping();
        dev.rebind_jacobian_ptrs();
        dev.snapshot_committed_state();
        Ok(dev)
    }

    /// Re-writes `node_mapping` and `state_idx` arrays inside `inst_data` (needed after
    /// `setup_instance` re-initializes the instance memory).
    fn rebind_node_and_state_mapping(&mut self) {
        let desc_ptr = self.lib.entries[self.desc_idx].ptr;
        // SAFETY: `desc_ptr` is valid for the lifetime of `self.lib`.
        let desc = unsafe { &*desc_ptr };
        let num_nodes = self.node_mna.len();
        let nmap_off = desc.node_mapping_offset as usize;
        if nmap_off + num_nodes * 4 <= desc.instance_size as usize {
            let inst_bytes = self.inst_data.as_mut_ptr() as *mut u8;
            for (ni, &mna) in self.node_mna.iter().enumerate() {
                let val: u32 = if mna == 0 { 0 } else { (ni + 1) as u32 };
                // SAFETY: bounds checked above; `write_unaligned` is safe for any byte offset.
                unsafe {
                    ptr::write_unaligned(inst_bytes.add(nmap_off + ni * 4) as *mut u32, val);
                }
            }
        }
        let num_states = desc.num_states as usize;
        if num_states > 0 {
            let soff = desc.state_idx_off as usize;
            if soff + num_states * 4 <= desc.instance_size as usize {
                let inst_bytes = self.inst_data.as_mut_ptr() as *mut u8;
                for si in 0..num_states {
                    // SAFETY: bounds checked above.
                    unsafe {
                        ptr::write_unaligned(inst_bytes.add(soff + si * 4) as *mut u32, si as u32);
                    }
                }
            }
        }
    }

    /// Returns `true` if this OSDI device exposes a readable real (`f64`) parameter named `param`.
    pub fn has_real_param(&self, param: &str) -> bool {
        let entry = &self.lib.entries[self.desc_idx];
        let Some(pinfo) = entry.param_lookup.get(&param.to_ascii_lowercase()) else {
            return false;
        };
        if pinfo.ty != PARA_TY_REAL {
            return false;
        }
        // SAFETY: `entry.ptr` is valid for the lifetime of `self.lib`; `inst_data` / `model_data`
        // match `desc.instance_size` / `desc.model_size`.
        unsafe {
            let desc = &*entry.ptr;
            let inst_ptr = self.inst_data.as_ptr() as *mut c_void;
            let model_ptr = self.model_data.as_ptr() as *mut c_void;
            let islot = (desc.access)(
                inst_ptr,
                model_ptr,
                pinfo.id,
                ACCESS_FLAG_READ | ACCESS_FLAG_INSTANCE,
            );
            if !islot.is_null() {
                return true;
            }
            if !pinfo.is_instance {
                let mslot = (desc.access)(ptr::null_mut(), model_ptr, pinfo.id, ACCESS_FLAG_READ);
                return !mslot.is_null();
            }
        }
        false
    }

    /// The actual value after setup, including descriptor defaults. Integer
    /// selectors and model-only slots are not continuous instance parameters.
    pub fn real_instance_parameter(&self, name: &str) -> Option<f64> {
        let (_, v, instance) = self.read_real_parameter(name).ok()?;
        instance.then_some(v)
    }

    fn read_real_parameter(&self, param_name: &str) -> SimResult<(&OsdiParamInfo, f64, bool)> {
        let entry = &self.lib.entries[self.desc_idx];
        let key = param_name.to_ascii_lowercase();
        let pinfo = entry.param_lookup.get(&key).ok_or_else(|| {
            SimError::TopologyError(format!(
                "OSDI device `{}` (model `{}`) has no parameter `{param_name}`",
                self.name, self.model_name
            ))
        })?;
        if pinfo.ty != PARA_TY_REAL {
            return Err(SimError::TopologyError(format!(
                "OSDI parameter `{}.{param_name}` is not a real-valued parameter",
                self.name
            )));
        }

        // Read nominal parameter value and determine whether it lives on instance or model.
        let (theta, is_inst_slot) = unsafe {
            let desc = &*entry.ptr;
            let inst_ptr = self.inst_data.as_ptr() as *mut c_void;
            let model_ptr = self.model_data.as_ptr() as *mut c_void;
            let islot = (desc.access)(
                inst_ptr,
                model_ptr,
                pinfo.id,
                ACCESS_FLAG_READ | ACCESS_FLAG_INSTANCE,
            );
            if !islot.is_null() {
                (ptr::read_unaligned(islot as *const f64), true)
            } else if !pinfo.is_instance {
                let mslot = (desc.access)(ptr::null_mut(), model_ptr, pinfo.id, ACCESS_FLAG_READ);
                if mslot.is_null() {
                    return Err(SimError::TopologyError(format!(
                        "OSDI parameter `{}.{param_name}` is not accessible",
                        self.name
                    )));
                }
                (ptr::read_unaligned(mslot as *const f64), false)
            } else {
                return Err(SimError::TopologyError(format!(
                    "OSDI parameter `{}.{param_name}` is not accessible",
                    self.name
                )));
            }
        };
        if !theta.is_finite() {
            return Err(SimError::TopologyError(format!(
                "OSDI parameter `{}.{param_name}` has non-finite value {theta}",
                self.name
            )));
        }

        Ok((pinfo, theta, is_inst_slot))
    }

    /// Evaluates the DC resistive residual derivative $\partial F_{\text{dev}}(x^*, \theta) / \partial \theta$
    /// with respect to a real OSDI instance or model parameter at fixed node voltages `voltages`,
    /// returning `(mna_node_1based, dF_dtheta)` pairs for all non-ground nodes.
    pub fn eval_dc_residual_param_derivative(
        &self,
        voltages: &[f64],
        param_name: &str,
    ) -> SimResult<Vec<(usize, f64)>> {
        let entry = &self.lib.entries[self.desc_idx];
        let (pinfo, theta, is_inst_slot) = self.read_real_parameter(param_name)?;
        let h = if theta.abs() > 0.0 {
            (theta.abs() * 1e-5).max(1e-12)
        } else {
            1e-9
        };

        let eval_residual_at = |val: f64| -> SimResult<Vec<f64>> {
            let mut trial = self.clone();
            let desc = unsafe { &*trial.lib.entries[trial.desc_idx].ptr };
            let sim_params =
                OsdiSimParams::new(trial.nominal_gmin, trial.nominal_gmin, trial.nominal_temp_c);
            let sim_paras = sim_params.as_abi();
            let inst_ptr = trial.inst_data.as_mut_ptr() as *mut c_void;
            let model_ptr = trial.model_data.as_mut_ptr() as *mut c_void;

            // SAFETY: `trial` owns valid aligned `inst_data` and `model_data` buffers.
            unsafe {
                if is_inst_slot {
                    let slot = (desc.access)(
                        inst_ptr,
                        model_ptr,
                        pinfo.id,
                        ACCESS_FLAG_SET | ACCESS_FLAG_INSTANCE,
                    );
                    write_osdi_param(slot, pinfo.ty, val);
                } else {
                    let mslot =
                        (desc.access)(ptr::null_mut(), model_ptr, pinfo.id, ACCESS_FLAG_SET);
                    write_osdi_param(mslot, pinfo.ty, val);
                    let mut m_info = OsdiInitInfoC::default();
                    (desc.setup_model)(ptr::null_mut(), model_ptr, &sim_paras, &mut m_info);
                    m_info.check(&format!("setup_model `{}`", trial.model_name), &entry.meta)?;
                }
                let mut i_info = OsdiInitInfoC::default();
                (desc.setup_instance)(
                    ptr::null_mut(),
                    inst_ptr,
                    model_ptr,
                    trial.temp_kelvin,
                    entry.num_terminals as u32,
                    &sim_paras,
                    &mut i_info,
                );
                i_info.check(&format!("setup_instance `{}`", trial.name), &entry.meta)?;
            }
            trial.rebind_node_and_state_mapping();
            trial.rebind_jacobian_ptrs();
            trial.load_voltages(voltages);
            trial.run_eval(0.0, CALC_RESIST_RESIDUAL | ANALYSIS_DC | ANALYSIS_STATIC)?;
            trial.rhs_local.fill(0.0);
            // SAFETY: `rhs_local` has length `num_nodes + 1` matching `node_mapping`.
            unsafe {
                (desc.load_residual_resist)(
                    trial.inst_data.as_mut_ptr() as *mut c_void,
                    trial.model_data.as_mut_ptr() as *mut c_void,
                    trial.rhs_local.as_mut_ptr(),
                );
            }
            Ok(trial.rhs_local)
        };

        let f_plus = eval_residual_at(theta + h)?;
        let f_minus = eval_residual_at(theta - h)?;
        let inv_2h = 0.5 / h;
        let mut out = Vec::with_capacity(self.node_mna.len());
        for (k, &mna) in self.node_mna.iter().enumerate() {
            if mna > 0 {
                let df = (f_plus[k + 1] - f_minus[k + 1]) * inv_2h;
                out.push((mna, df));
            }
        }
        Ok(out)
    }

    /// Re-writes resistive and reactive Jacobian target pointers in `inst_data` to point into
    /// `self.jac_r` and `self.jac_c`.
    fn rebind_jacobian_ptrs(&mut self) {
        let desc_ptr = self.lib.entries[self.desc_idx].ptr;
        // SAFETY: `desc_ptr` is valid for the lifetime of `self.lib`.
        let desc = unsafe { &*desc_ptr };
        let inst_sz = desc.instance_size as usize;
        let inst_bytes = self.inst_data.as_mut_ptr() as *mut u8;
        let res_base_off = desc.jacobian_ptr_resist_offset as usize;
        let ptr_sz = std::mem::size_of::<*mut f64>();

        for i in 0..self.jac_r.len() {
            // SAFETY: `i < desc.num_jacobian_entries`.
            let je = unsafe { &*desc.jacobian_entries.add(i) };
            if (je.flags & JACOBIAN_ENTRY_RESIST) != 0 {
                let off = res_base_off + i * ptr_sz;
                if off + ptr_sz <= inst_sz {
                    let target = self.jac_r[i].as_ptr();
                    // SAFETY: `off + ptr_sz <= inst_sz`; `write_unaligned` is alignment-safe.
                    unsafe {
                        ptr::write_unaligned(inst_bytes.add(off) as *mut *mut f64, target);
                    }
                }
            }
            if (je.flags & JACOBIAN_ENTRY_REACT) != 0 && je.react_ptr_off != u32::MAX {
                let off = je.react_ptr_off as usize;
                if off + ptr_sz <= inst_sz {
                    let target = self.jac_c[i].as_ptr();
                    // SAFETY: `off + ptr_sz <= inst_sz`.
                    unsafe {
                        ptr::write_unaligned(inst_bytes.add(off) as *mut *mut f64, target);
                    }
                }
            }
        }
    }

    fn load_voltages(&mut self, voltages: &[f64]) {
        self.charge_time = None;
        self.reactive_linearization = false;
        self.v_local[0] = 0.0;
        for (i, &mna) in self.node_mna.iter().enumerate() {
            self.v_local[i + 1] = DeviceSoaBuffer::node_voltage(voltages, mna);
        }
    }

    fn run_eval(&mut self, abstime: f64, flags: u32) -> SimResult<()> {
        let desc_ptr = self.lib.entries[self.desc_idx].ptr;
        // SAFETY: `desc_ptr` is valid for the lifetime of `self.lib`.
        let desc = unsafe { &*desc_ptr };
        let prev_state_ptr = if self.prev_state.is_empty() {
            ptr::null()
        } else {
            self.prev_state.as_ptr()
        };
        let next_state_ptr = if self.next_state.is_empty() {
            ptr::null_mut()
        } else {
            self.next_state.as_mut_ptr()
        };
        // Generated `$simparam` code walks the sentinel-terminated arrays even for
        // parameters with a default. Keep the arrays alive throughout the callback.
        let sim_params = OsdiSimParams::new(self.gmin, self.nominal_gmin, self.nominal_temp_c);
        let mut sim_info = OsdiSimInfoC {
            paras: sim_params.as_abi(),
            abstime,
            prev_solve: self.v_local.as_ptr(),
            prev_state: prev_state_ptr,
            next_state: next_state_ptr,
            flags,
        };
        // SAFETY: all buffers (`inst_data`, `model_data`, `v_local`, state slices) are valid and
        // live across the FFI call.
        let ret = unsafe {
            (desc.eval)(
                ptr::null_mut(),
                self.inst_data.as_mut_ptr() as *mut c_void,
                self.model_data.as_mut_ptr() as *mut c_void,
                &mut sim_info,
            )
        };
        if ret & (EVAL_RET_FLAG_FATAL | EVAL_RET_FLAG_FINISH | EVAL_RET_FLAG_STOP) != 0 {
            return Err(SimError::OsdiError(format!(
                "device `{}` (model `{}`) stopped at t={abstime:e} (flags {ret:#x})",
                self.name, self.model_name
            )));
        }
        Ok(())
    }

    pub(crate) fn set_gmin(&mut self, gmin: f64) {
        if self.gmin != gmin {
            self.charge_time = None;
            self.reactive_linearization = false;
        }
        self.gmin = gmin;
    }

    pub(crate) fn set_time_invariant(&mut self, invariant: bool) -> bool {
        self.time_invariant = invariant && self.prev_state.is_empty();
        self.time_invariant
    }

    pub(crate) fn set_linearization_group(&mut self, group: usize) {
        self.linearization_group = Some(group);
    }

    pub(crate) fn linearization_group(&self) -> Option<usize> {
        self.linearization_group
    }

    pub(crate) fn near_linearization(&mut self, voltages: &[f64]) -> bool {
        if !self.time_invariant || !self.reactive_linearization {
            return false;
        }
        for ((delta, &base), &node) in self.delta_v[1..]
            .iter_mut()
            .zip(&self.v_local[1..])
            .zip(&self.node_mna)
        {
            *delta = DeviceSoaBuffer::node_voltage(voltages, node) - base;
            if !delta.is_finite() || delta.abs() > LINEARIZATION_VOLTAGE_DELTA {
                return false;
            }
        }
        true
    }

    /// Reuses a linearization of the same model, geometry, and temperature.
    /// DC requires coincident bias points. Transient reuse applies the charge
    /// Jacobian to correct the small change in bias at the accepted point.
    pub(crate) fn reuse_peer_linearization(&mut self, peer: &Self, voltages: &[f64]) -> bool {
        let tolerance = if peer.reactive_linearization {
            LINEARIZATION_VOLTAGE_DELTA
        } else {
            0.0
        };
        if !self
            .node_mna
            .iter()
            .zip(&peer.v_local[1..])
            .all(|(&node, &base)| {
                (DeviceSoaBuffer::node_voltage(voltages, node) - base).abs() <= tolerance
            })
        {
            return false;
        }
        self.v_local.copy_from_slice(&peer.v_local);
        self.rhs_local.copy_from_slice(&peer.rhs_local);
        for (dst, src) in self.jac_r.iter().zip(&peer.jac_r) {
            dst.set(src.get());
        }
        if peer.reactive_linearization {
            self.q_local.copy_from_slice(&peer.q_local);
            self.rhs_reactive.copy_from_slice(&peer.rhs_reactive);
            self.last_c_diag.copy_from_slice(&peer.last_c_diag);
            for (dst, src) in self.jac_c.iter().zip(&peer.jac_c) {
                dst.set(src.get());
            }
        }
        self.reactive_linearization = peer.reactive_linearization;
        self.charge_time = peer.charge_time;
        true
    }

    /// Evaluates the OSDI device at `voltages`, writing linearized conductances and Norton RHS
    /// currents into `cond` and `rhs`.
    pub fn evaluate(
        &mut self,
        voltages: &[f64],
        transient: bool,
        t_now: f64,
        a0: f64,
        cond: &mut [f64],
        rhs: &mut [f64],
    ) -> SimResult<()> {
        self.linearize(voltages, transient, t_now, a0)?;
        self.stamp(a0, cond, rhs);
        Ok(())
    }

    pub(crate) fn linearize(
        &mut self,
        voltages: &[f64],
        transient: bool,
        t_now: f64,
        a0: f64,
    ) -> SimResult<()> {
        let do_react = transient && self.has_react && a0 > 0.0;
        if do_react && self.near_linearization(voltages) {
            return Ok(());
        }
        self.load_voltages(voltages);
        let mut flags = CALC_RESIST_RESIDUAL | CALC_RESIST_JACOBIAN;
        if do_react {
            flags |= CALC_REACT_RESIDUAL | CALC_REACT_JACOBIAN;
        }
        flags |= if transient {
            ANALYSIS_TRAN
        } else {
            ANALYSIS_DC | ANALYSIS_STATIC
        };

        self.run_eval(t_now, flags)?;
        if !self.next_state.is_empty() {
            self.prev_state.copy_from_slice(&self.next_state);
        }

        self.rhs_local.fill(0.0);
        self.jac_r.iter().for_each(|v| v.set(0.0));

        let desc_ptr = self.lib.entries[self.desc_idx].ptr;
        // SAFETY: `desc_ptr` and all local target buffers are valid and live.
        unsafe {
            let desc = &*desc_ptr;
            let inst_ptr = self.inst_data.as_mut_ptr() as *mut c_void;
            let model_ptr = self.model_data.as_mut_ptr() as *mut c_void;
            (desc.load_spice_rhs_dc)(
                inst_ptr,
                model_ptr,
                self.rhs_local.as_mut_ptr(),
                self.v_local.as_ptr(),
            );
            (desc.load_jacobian_resist)(inst_ptr, model_ptr);
            if do_react {
                self.q_local.fill(0.0);
                self.jac_c.iter().for_each(|v| v.set(0.0));
                (desc.load_residual_react)(inst_ptr, model_ptr, self.q_local.as_mut_ptr());
                (desc.load_jacobian_react)(inst_ptr, model_ptr, 1.0);
            }
        }

        // Form the transient companion stamp in local buffers. Each f64 is written
        // by just one device even when several mapped nodes collapse together.
        if do_react {
            self.last_c_diag.fill(0.0);
            self.rhs_reactive.fill(0.0);
            for (j, &(n1, n2)) in self.jac_nodes.iter().enumerate() {
                let c_val = self.jac_c[j].get();
                if n1 == n2 {
                    self.last_c_diag[n1] += c_val.abs();
                }
                self.rhs_reactive[n1 + 1] += c_val * self.v_local[n2 + 1];
            }
            self.charge_time = Some(t_now);
            self.reactive_linearization = true;
        }
        Ok(())
    }

    /// Evaluate resistive and reactive terms at the same phase, with no
    /// integration history, stale linearization or limiter state from another phase.
    pub fn harmonic_stamp(
        &mut self,
        x: &[f64],
        time: f64,
        cond: &mut [f64],
        rhs: &mut [f64],
        q: &mut [f64],
        mut derivative: impl FnMut(usize, usize, f64),
    ) -> SimResult<()> {
        self.restore_committed_state();
        self.linearize(x, true, time, 1.0)?;
        self.reactive_linearization = false;
        self.stamp(0.0, cond, rhs);
        if self.has_react {
            for (i, &node) in self.node_mna.iter().enumerate() {
                if node != 0 {
                    q[node - 1] += self.q_local[i + 1];
                }
            }
            for (j, &(r, c)) in self.jac_nodes.iter().enumerate() {
                let (r, c) = (self.node_mna[r], self.node_mna[c]);
                if r != 0 && c != 0 {
                    derivative(r - 1, c - 1, self.jac_c[j].get());
                }
            }
        }
        Ok(())
    }

    /// Only the five-terminal VBIC descriptor has a thermal fifth pin.
    pub fn vbic_thermal_node(&self) -> Option<usize> {
        let entry = &self.lib.entries[self.desc_idx];
        (entry.num_terminals == 5 && entry.meta.name.to_ascii_lowercase().starts_with("vbic"))
            .then(|| self.node_mna[4])
            .filter(|&node| node != 0)
    }

    /// Resistive current entering one external pin, including collapsed nodes.
    pub fn terminal_current(&mut self, x: &[f64], pin: usize) -> SimResult<f64> {
        self.linearize(x, false, 0., 0.)?;
        let node = self.node_mna[pin];
        let mut i = 0.;
        for (k, &n) in self.node_mna.iter().enumerate() {
            if node == n {
                i -= self.rhs_local[k + 1];
            }
        }
        for (j, &(r, c)) in self.jac_nodes.iter().enumerate() {
            if self.node_mna[r] == node {
                i += self.jac_r[j].get() * self.v_local[c + 1];
            }
        }
        Ok(i)
    }

    pub(crate) fn stamp(&self, a0: f64, cond: &mut [f64], rhs: &mut [f64]) {
        if self.reactive_linearization {
            for (j, &slot) in self.jac_cond_idx.iter().enumerate() {
                if slot != u32::MAX {
                    cond[slot as usize] = self.jac_r[j].get() + a0 * self.jac_c[j].get();
                }
            }
            for (k, &slot) in self.node_rhs_idx.iter().enumerate() {
                if slot != u32::MAX {
                    let state = &self.charges[k];
                    let delta_q = self.q_local[k + 1] - state.q_prev;
                    rhs[slot as usize] = self.rhs_local[k + 1]
                        + a0 * (self.rhs_reactive[k + 1] - delta_q)
                        - state.hist;
                }
            }
        } else {
            for (&slot, value) in self.jac_cond_idx.iter().zip(&self.jac_r) {
                if slot != u32::MAX {
                    cond[slot as usize] = value.get();
                }
            }
            for (&slot, &value) in self.node_rhs_idx.iter().zip(&self.rhs_local[1..]) {
                if slot != u32::MAX {
                    rhs[slot as usize] = value;
                }
            }
        }
    }

    fn sample_charge(&mut self, x: &[f64], t: f64, analysis: u32) -> SimResult<()> {
        self.load_voltages(x);
        self.run_eval(t, CALC_REACT_RESIDUAL | analysis)?;
        self.q_local.fill(0.0);
        let desc_ptr = self.lib.entries[self.desc_idx].ptr;
        // SAFETY: `desc_ptr` and the instance, model and charge buffers remain live across the call.
        unsafe {
            ((*desc_ptr).load_residual_react)(
                self.inst_data.as_mut_ptr().cast(),
                self.model_data.as_mut_ptr().cast(),
                self.q_local.as_mut_ptr(),
            );
        }
        self.charge_time = Some(t);
        Ok(())
    }

    /// Snapshots the current OSDI limiter state and instance memory as the last accepted step.
    pub fn snapshot_committed_state(&mut self) {
        self.committed_prev_state.copy_from_slice(&self.prev_state);
        self.committed_inst_data.copy_from_slice(&self.inst_data);
    }

    /// Restores OSDI limiter state and instance memory to the last accepted step snapshot,
    /// discarding any state mutated during a rejected or rolled-back tentative step.
    pub fn restore_committed_state(&mut self) {
        self.prev_state.copy_from_slice(&self.committed_prev_state);
        self.next_state.copy_from_slice(&self.committed_prev_state);
        self.inst_data.copy_from_slice(&self.committed_inst_data);
        self.rebind_node_and_state_mapping();
        self.rebind_jacobian_ptrs();
        self.charge_time = None;
        self.reactive_linearization = false;
    }

    /// Initializes per-node charge histories at the DC operating point `x`.
    pub fn start_charges(&mut self, x: &[f64]) -> SimResult<()> {
        if self.has_react {
            self.sample_charge(x, 0.0, ANALYSIS_TRAN | ANALYSIS_IC | ANALYSIS_STATIC)?;
            self.q_sample.copy_from_slice(&self.q_local);
            for (k, st) in self.charges.iter_mut().enumerate() {
                st.start(self.q_local[k + 1]);
            }
        }
        self.snapshot_committed_state();
        Ok(())
    }

    /// Updates per-node charge integration histories for the next transient step.
    pub fn set_charge_history(&mut self, _a1: f64, a2: f64, uses_rate: bool) {
        if !self.has_react {
            return;
        }
        for st in &mut self.charges {
            // Since a0 + a1 + a2 = 0, integrate differences from q_prev.
            // This avoids scaling two nearly equal normalized NQS charges by 1/h.
            st.hist = a2 * (st.q_prev2 - st.q_prev) - if uses_rate { st.i_prev } else { 0.0 };
        }
    }

    /// Refreshes the charge sample if Newton returned an iterate newer than the
    /// last device evaluation. The LTE estimate and commit both use this sample.
    pub(crate) fn refresh_charges(&mut self, x: &[f64], t: f64) -> SimResult<()> {
        if !self.has_react {
            return Ok(());
        }
        if self.near_linearization(x) {
            self.q_sample.copy_from_slice(&self.q_local);
            // Correct the cached charge with the same conservative Jacobian
            // as the stamp. The omitted term is second order in delta_v.
            for (j, &(row, col)) in self.jac_nodes.iter().enumerate() {
                self.q_sample[row + 1] += self.jac_c[j].get() * self.delta_v[col + 1];
            }
            return Ok(());
        }
        let latest = self.charge_time == Some(t)
            && self
                .node_mna
                .iter()
                .zip(&self.v_local[1..])
                .all(|(&mna, &v)| DeviceSoaBuffer::node_voltage(x, mna).to_bits() == v.to_bits());
        if !latest {
            self.sample_charge(x, t, ANALYSIS_TRAN)?;
        }
        self.q_sample.copy_from_slice(&self.q_local);
        Ok(())
    }

    /// Commits the charges sampled at the accepted point with leading coefficient `a0`.
    pub(crate) fn commit_sampled_charges(&mut self, a0: f64) {
        if self.has_react {
            for (k, st) in self.charges.iter_mut().enumerate() {
                let q = self.q_sample[k + 1];
                st.i_prev = a0 * (q - st.q_prev) + st.hist;
                st.q_prev3 = st.q_prev2;
                st.q_prev2 = st.q_prev;
                st.q_prev = q;
            }
        }
        self.snapshot_committed_state();
    }

    /// Commits accepted reactive charges at solution `x` at time zero with coefficient `a0`.
    pub fn commit_charges(&mut self, x: &[f64], a0: f64) -> SimResult<()> {
        self.refresh_charges(x, 0.0)?;
        self.commit_sampled_charges(a0);
        Ok(())
    }

    /// Yields `(q, q_n, q_{n-1}, q_{n-2}, c_est)` for each reactive node (for LTE step control).
    pub fn for_each_charge(&self, mut f: impl FnMut(f64, f64, f64, f64, f64)) {
        if !self.has_react {
            return;
        }
        for (k, st) in self.charges.iter().enumerate() {
            if self.node_mna[k] > 0 {
                f(
                    self.q_sample[k + 1],
                    st.q_prev,
                    st.q_prev2,
                    st.q_prev3,
                    self.last_c_diag[k],
                );
            }
        }
    }

    /// Evaluates the small-signal reactive capacitance matrix $C$ at DC operating point `x`
    /// for `.ac` analysis, returning `(row_mna_0based, col_mna_0based, c_val)` triplets.
    pub fn eval_ac_capacitance(&mut self, x: &[f64]) -> SimResult<Vec<(usize, usize, f64)>> {
        if !self.has_react {
            return Ok(Vec::new());
        }
        self.load_voltages(x);
        self.run_eval(0.0, CALC_REACT_JACOBIAN | ANALYSIS_AC)?;
        self.jac_c.iter().for_each(|v| v.set(0.0));
        let desc_ptr = self.lib.entries[self.desc_idx].ptr;
        // SAFETY: `desc_ptr` and `jac_c` pointers are valid.
        unsafe {
            let desc = &*desc_ptr;
            (desc.load_jacobian_react)(
                self.inst_data.as_mut_ptr() as *mut c_void,
                self.model_data.as_mut_ptr() as *mut c_void,
                1.0,
            );
        }
        let mut out = Vec::new();
        for (j, &(n1, n2)) in self.jac_nodes.iter().enumerate() {
            let c = self.jac_c[j].get();
            if c != 0.0 {
                let r_mna = self.node_mna[n1];
                let c_mna = self.node_mna[n2];
                if r_mna > 0 && c_mna > 0 {
                    out.push((r_mna - 1, c_mna - 1, c));
                }
            }
        }
        Ok(out)
    }

    /// Evaluates OSDI noise spectral densities at frequency `freq` (Hz) for `.noise` analysis,
    /// returning `(node_1_mna, node_2_mna, psd_a2_per_hz)` for each noise source.
    pub fn eval_noise(&mut self, x: &[f64], freq: f64) -> SimResult<Vec<(usize, usize, f64)>> {
        let num_noise = self.lib.entries[self.desc_idx].noise_pairs.len();
        if num_noise == 0 {
            return Ok(Vec::new());
        }
        self.load_voltages(x);
        self.run_eval(0.0, CALC_NOISE | ANALYSIS_NOISE)?;
        let mut dens = vec![0.0_f64; num_noise];
        let desc_ptr = self.lib.entries[self.desc_idx].ptr;
        // SAFETY: `desc_ptr`, `inst_data`, `model_data`, and `dens` (`len == num_noise_src`) are valid.
        unsafe {
            let desc = &*desc_ptr;
            (desc.load_noise)(
                self.inst_data.as_mut_ptr() as *mut c_void,
                self.model_data.as_mut_ptr() as *mut c_void,
                freq,
                dens.as_mut_ptr(),
            );
        }
        Ok(self.lib.entries[self.desc_idx]
            .noise_pairs
            .iter()
            .zip(dens)
            .filter_map(|(&(n1, n2), s)| {
                if s > 0.0 && n1 < self.node_mna.len() && n2 < self.node_mna.len() {
                    Some((self.node_mna[n1], self.node_mna[n2], s))
                } else {
                    None
                }
            })
            .collect())
    }
}

unsafe fn write_osdi_param(slot: *mut c_void, ty: u32, val: f64) {
    if slot.is_null() {
        return;
    }
    match ty {
        PARA_TY_REAL => {
            // SAFETY: caller verified `ty == PARA_TY_REAL` and `slot` came from OSDI `access`.
            unsafe {
                ptr::write_unaligned(slot as *mut f64, val);
            }
        }
        PARA_TY_INT => {
            // SAFETY: caller verified `ty == PARA_TY_INT` and `slot` came from OSDI `access`.
            unsafe {
                ptr::write_unaligned(slot as *mut i32, val.round() as i32);
            }
        }
        _ => {}
    }
}

/// High-level OSDI library wrapper (maintains backwards compatibility with `OsdiLibrary` API).
pub struct OsdiLibrary {
    loaded: Option<Arc<OsdiLoadedLibrary>>,
    pub descriptors: Vec<OsdiDescriptor>,
}

impl OsdiLibrary {
    /// Loads a real OpenVAF-compiled OSDI v0.3 / v0.4 shared library from disk and parses its
    /// exported descriptors.
    pub fn load_from_path(path: impl AsRef<Path>) -> SimResult<Self> {
        let loaded = OsdiLoadedLibrary::load(path)?;
        let descriptors = loaded.descriptors();
        Ok(Self {
            loaded: Some(loaded),
            descriptors,
        })
    }

    /// Returns the underlying live [`OsdiLoadedLibrary`] if loaded from disk.
    pub fn runtime_library(&self) -> Option<Arc<OsdiLoadedLibrary>> {
        self.loaded.as_ref().map(Arc::clone)
    }

    /// Creates an in-memory OSDI library registry pre-populated with built-in BSIM4 and BSIM-CMG
    /// metadata descriptors.
    pub fn with_builtin_models() -> Self {
        Self {
            loaded: None,
            descriptors: vec![
                OsdiDescriptor::builtin_bsim4(),
                OsdiDescriptor::builtin_bsim_cmg(),
            ],
        }
    }
}
