//! Core data structures, numerical types (`Df64`, `Dual`), zero-copy SPICE netlist parser,
//! 64-byte aligned Structure-of-Arrays (`DeviceSoaBuffer`), conflict-free sparse matrix
//! `CscGatherTable`, hardware [`ComputeBackend`] trait, and OpenVAF/OSDI v0.3 interface.

pub mod backend;
pub mod devices_ext;
pub mod diag;
pub mod error;
pub mod expr;
pub mod ext;
pub mod include;
pub mod limits;
pub mod mos_models;
pub mod netlist;
pub mod osdi;
pub mod precision;
pub mod rf;
pub mod soa;
pub mod sparse;
pub mod temperature;
pub mod touchstone;

pub use backend::ComputeBackend;
pub use diag::{Diagnostic, Severity};
pub use error::{SimError, SimResult};
pub use ext::ExtDevices;
pub use limits::ResourceLimits;
pub use netlist::{
    parse_netlist, parse_netlist_file, parse_netlist_file_with_osdi, parse_netlist_source_at,
    parse_netlist_with_limits, parse_netlist_with_osdi, parse_spice_number, AcSweepType,
    AnalysisCmd, CircuitBuilder, DcSweep, DiodeModelParams, MosfetModelParams, MosfetType, Netlist,
    OsdiDeviceInstance, OsdiModelCard, SourceWaveform, TouchstoneNPortInstance,
};
pub use osdi::{
    OsdiDescriptor, OsdiLibrary, OsdiLoadedLibrary, OsdiModelInstance, OsdiRuntimeDevice,
};
pub use precision::{Df64, Dual};
pub use soa::{
    compile_netlist, intrinsic_diode_kernel_eval_with_derivatives,
    intrinsic_diode_kernel_msl_shader, intrinsic_diode_kernel_wgsl_shader,
    intrinsic_mosfet_kernel_eval_with_derivatives, intrinsic_mosfet_kernel_msl_shader,
    intrinsic_mosfet_kernel_wgsl_shader, AlignedVec, CompiledTopology, DeviceSoaBuffer,
};
pub use sparse::{CscGatherTable, CscMatrix, CsrMatrix, GatherTerm, JaggedTerms};
pub use touchstone::TouchstoneNetwork;
pub mod watchdog;
