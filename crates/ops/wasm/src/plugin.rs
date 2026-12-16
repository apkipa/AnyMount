//! External `<home>/plugins/*.wasm` (and adjacent `plugins/*.wasm`) discovery and lazy-compiled
//! registry for `anymount-op-wasm`.
//!
//! Discovery reads ONLY the `"anymount.descriptor"` WASM Custom Section (microseconds, zero JIT).
//! Full `WasmModule` compilation happens lazily on first graph build that actually references
//! the plugin.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use crate::runtime::{WasmModule, WasmPluginDescriptor, parse_custom_section_descriptor};

const MAX_PLUGIN_WASM_BYTES: u64 = 32 * 1024 * 1024;

/// Origin of a registered [`WasmPluginEntry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WasmPluginOrigin {
    /// Loaded from a `.wasm` file on disk (e.g. `<home>/plugins/<id>.wasm`).
    File(PathBuf),
    /// Registered programmatically from in-memory WASM bytes.
    InMemory,
}

impl WasmPluginOrigin {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::File(_) => "file",
            Self::InMemory => "memory",
        }
    }
}

#[derive(Debug, Clone)]
enum LazyModuleSource {
    File(PathBuf),
    Compiled(Arc<WasmModule>),
}

/// One discovered external WASM plugin entry with eager metadata and lazy JIT compilation.
#[derive(Debug, Clone)]
pub struct WasmPluginEntry {
    pub id: String,
    descriptor: WasmPluginDescriptor,
    pub origin: WasmPluginOrigin,
    source: LazyModuleSource,
    compiled: Arc<OnceLock<Result<Arc<WasmModule>, String>>>,
}

impl WasmPluginEntry {
    /// Constructs an entry from an already-compiled [`WasmModule`].
    pub fn from_compiled(
        id: impl Into<String>,
        module: Arc<WasmModule>,
        origin: WasmPluginOrigin,
    ) -> Self {
        let descriptor = module.descriptor().clone();
        let compiled = Arc::new(OnceLock::new());
        let _ = compiled.set(Ok(Arc::clone(&module)));
        Self {
            id: id.into(),
            descriptor,
            origin,
            source: LazyModuleSource::Compiled(module),
            compiled,
        }
    }

    /// Constructs a lazily-compiled entry backed by a `.wasm` file whose descriptor was
    /// already parsed from its `"anymount.descriptor"` Custom Section.
    pub fn from_file_descriptor(
        id: impl Into<String>,
        descriptor: WasmPluginDescriptor,
        path: PathBuf,
    ) -> Self {
        Self {
            id: id.into(),
            descriptor,
            origin: WasmPluginOrigin::File(path.clone()),
            source: LazyModuleSource::File(path),
            compiled: Arc::new(OnceLock::new()),
        }
    }

    pub fn descriptor(&self) -> &WasmPluginDescriptor {
        &self.descriptor
    }

    /// Returns the compiled [`WasmModule`], compiling and caching it lazily on first use.
    pub fn get_or_compile(&self) -> Result<Arc<WasmModule>, String> {
        self.compiled
            .get_or_init(|| match &self.source {
                LazyModuleSource::Compiled(m) => Ok(Arc::clone(m)),
                LazyModuleSource::File(path) => load_wasm_file(&self.id, path),
            })
            .clone()
    }
}

/// Validates a WASM plugin ID (`[a-z0-9_-]`, 1..=64 chars, no path traversal).
pub fn validate_plugin_id(id: &str) -> Result<String, String> {
    let trimmed = id.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return Err("WASM plugin id must be 1..=64 characters".to_string());
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
    {
        return Err(format!(
            "invalid WASM plugin id '{trimmed}': only lowercase a-z, 0-9, '_', '-' allowed"
        ));
    }
    Ok(trimmed.to_string())
}

/// Registry holding discovered external `*.wasm` transcode plugins.
#[derive(Debug, Clone, Default)]
pub struct WasmPluginRegistry {
    plugins: BTreeMap<String, WasmPluginEntry>,
}

impl WasmPluginRegistry {
    /// Creates an empty plugin registry (no compiled-in `.wasm` binaries).
    pub fn new() -> Self {
        Self::default()
    }

    /// Scans a single directory (e.g. `<home>/plugins/`) for `*.wasm` plugins without JIT-compiling.
    /// Invalid `.wasm` files are collected as non-fatal error strings.
    pub fn load_from_dir(dir: &Path) -> (Self, Vec<String>) {
        Self::load_from_dirs([dir])
    }

    /// Scans multiple plugin directories in order; later directories override earlier ones
    /// (for example `[<exe_dir>/plugins, <home>/plugins]` so user plugins override release bundles).
    ///
    /// Reads only the `"anymount.descriptor"` WASM Custom Section — zero JIT compilation at startup.
    pub fn load_from_dirs<'a>(dirs: impl IntoIterator<Item = &'a Path>) -> (Self, Vec<String>) {
        let mut reg = Self::new();
        let mut errors = Vec::new();
        for dir in dirs {
            let Ok(entries) = fs::read_dir(dir) else {
                continue;
            };
            let mut files: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.is_file()
                        && p.extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|e| e.eq_ignore_ascii_case("wasm"))
                })
                .collect();
            files.sort();

            for path in files {
                let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                let id = match validate_plugin_id(&stem.to_ascii_lowercase()) {
                    Ok(id) => id,
                    Err(e) => {
                        errors.push(format!("{}: {e}", path.display()));
                        continue;
                    }
                };
                match inspect_wasm_file(&id, &path) {
                    Ok(descriptor) => {
                        reg.insert(WasmPluginEntry::from_file_descriptor(id, descriptor, path));
                    }
                    Err(e) => errors.push(format!("{}: {e}", path.display())),
                }
            }
        }
        (reg, errors)
    }

    pub fn insert(&mut self, entry: WasmPluginEntry) {
        self.plugins.insert(entry.id.clone(), entry);
    }

    pub fn get(&self, id: &str) -> Option<&WasmPluginEntry> {
        self.plugins.get(id)
    }

    pub fn list(&self) -> Vec<&WasmPluginEntry> {
        self.plugins.values().collect()
    }

    pub fn ids(&self) -> Vec<&str> {
        self.plugins.keys().map(String::as_str).collect()
    }

    pub fn into_arc(self) -> Arc<Self> {
        Arc::new(self)
    }
}

fn read_bounded_wasm_bytes(path: &Path) -> Result<Vec<u8>, String> {
    let meta = fs::metadata(path)
        .map_err(|e| format!("failed to stat wasm plugin '{}': {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "wasm plugin '{}' is not a regular file",
            path.display()
        ));
    }
    if meta.len() > MAX_PLUGIN_WASM_BYTES {
        return Err(format!(
            "wasm plugin '{}' exceeds {} MiB limit",
            path.display(),
            MAX_PLUGIN_WASM_BYTES / (1024 * 1024)
        ));
    }
    fs::read(path).map_err(|e| format!("failed to read wasm plugin '{}': {e}", path.display()))
}

/// Reads and parses ONLY the `"anymount.descriptor"` Custom Section from a `.wasm` file (zero JIT).
pub fn inspect_wasm_file(fallback_id: &str, path: &Path) -> Result<WasmPluginDescriptor, String> {
    let bytes = read_bounded_wasm_bytes(path)?;
    parse_custom_section_descriptor(fallback_id, &bytes)
}

/// Loads and compiles a `.wasm` file from disk (bounded to 32 MiB).
pub fn load_wasm_file(fallback_id: &str, path: &Path) -> Result<Arc<WasmModule>, String> {
    let bytes = read_bounded_wasm_bytes(path)?;
    WasmModule::compile(fallback_id, &bytes)
}

/// Resolves a relative file path (`plugin_file`) against `<home>` when available.
pub fn resolve_home_relative_path(raw: &str, home_dir: Option<&Path>) -> PathBuf {
    let p = PathBuf::from(raw);
    if p.is_absolute() {
        p
    } else if let Some(home) = home_dir {
        home.join(p)
    } else {
        p
    }
}
