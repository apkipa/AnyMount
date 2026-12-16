#![forbid(unsafe_code)]

//! L2 sandboxed WebAssembly (`wasmtime` Cranelift JIT default / optional `wasmi` interpreter)
//! `File -> File` virtual transcoding operator for AnyMount.
//!
//! Designed around an engine-agnostic C-ABI linear-memory guest contract (`anymount_wasm_v1`)
//! so `.wasm` plugins compiled from Rust, C, Zig, or AssemblyScript work identically on both
//! `backend-wasmtime` (Cranelift JIT + `+simd128` + epoch interruption) and optional
//! `backend-wasmi` (lightweight pure-Rust interpreter + fuel metering).

#[cfg(all(feature = "backend-wasmi", not(feature = "backend-wasmtime")))]
mod backend_wasmi;
#[cfg(feature = "backend-wasmtime")]
mod backend_wasmtime;
#[cfg(feature = "graph")]
mod graph_binding;
mod node;
mod plugin;
mod runtime;

#[cfg(feature = "graph")]
pub use graph_binding::{register, register_with_plugins_and_home};
pub use node::{
    OutputNaming, WasmNode, WasmNodeOptions, WasmPolicy, WasmPolicyPatch, WasmProbePool,
};
pub use plugin::{
    WasmPluginEntry, WasmPluginOrigin, WasmPluginRegistry, inspect_wasm_file, load_wasm_file,
    resolve_home_relative_path, validate_plugin_id,
};
pub use runtime::{
    ACTIVE_WASM_BACKEND, ProbeOutcome, ProbeOutput, SUPPORTED_ABI_VERSION,
    WASM_DESCRIPTOR_SECTION, WasmModule, WasmParamDefault, WasmParamKind, WasmParamOption,
    WasmParamSpec, WasmPluginDescriptor, WasmSandboxLimits, WasmSiblingDep,
    parse_custom_section_descriptor,
};
