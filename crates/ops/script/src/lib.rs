//! QuickBMS-model cold-path sandboxed Rhai script archive format driver (`anymount-op-script`).
//!
//! Instead of running interpreted script code on every OS `ReadFile` / HTTP `GET` request,
//! [`ScriptFormat`] (used inside [`anymount_archive::UnpackNode`] or via the `unpack_script`
//! graph node) executes a sandboxed Rhai script **once** on the archive cold path
//! (offloaded via `blocking::unblock`, cached in a bounded `moka` W-TinyLFU TOC pool, and
//! validated against `(BlobFingerprint, script_hash)`).
//!
//! The script parses arbitrary proprietary binary headers / TOCs (including encrypted or
//! compressed headers via QuickBMS-style `mem_reader` `MEMORY_FILE`s and `path-charset`
//! legacy codepages) and emits lightweight read recipes that materialize into native
//! `anymount-core` [`anymount_core::BlobPlan`]s (`subrange`, `XorRepeatingKeyKernel`,
//! `FlateStreamReader`, `ExtentTable`, or `from_memory`), keeping the hot path 100% native.

use std::fmt;
use std::sync::Arc;

use anymount_archive::{ArchiveFormat, ArchiveInput, ArchiveParseOpts, ArchiveToc};
pub use anymount_archive::DuplicateEntryPolicy;
use anymount_core::{IoCtx, MaybeAsync, NodeKey, VfsError, VfsErrorKind, VfsResult};
use parking_lot::Mutex;
use rhai::{AST, EvalAltResult, Scope};

mod plan;
mod preset;
mod reader;
mod rhai_api;

pub use preset::{
    PresetOrigin, SCRIPT_API_QUICK_REF, ScriptPreset, ScriptPresetRegistry, parse_preset_source,
    validate_preset_id,
};

use plan::{ScriptToc, TocCollector};
use reader::BinaryReader;
use rhai_api::{base_sandbox_engine, build_runtime_engine};

const DEFAULT_MAX_SCRIPT_OPS: u64 = 5_000_000;
pub(crate) const MAX_COLD_READ_BYTES: usize = 64 * 1024 * 1024;

/// Pluggable QuickBMS-model Rhai script [`ArchiveFormat`] driver.
///
/// Can either be instantiated via the `type = "unpack_script"` graph node or registered
/// directly into an [`anymount_archive::ArchiveRegistry`] alongside ZIP/7z/RAR so custom binary
/// containers can even unpack recursively inside standard archives (e.g. `release.7z/data.mypak/`).
#[derive(Clone)]
pub struct ScriptFormat {
    id: String,
    display_name: String,
    suffixes: Vec<String>,
    magics: Vec<Vec<u8>>,
    default_enabled: bool,
    ast: Arc<AST>,
    script_hash: u64,
    max_ops: u64,
}

impl fmt::Debug for ScriptFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScriptFormat")
            .field("id", &self.id)
            .field("display_name", &self.display_name)
            .field("suffixes", &self.suffixes)
            .field("magics_count", &self.magics.len())
            .field("default_enabled", &self.default_enabled)
            .field("script_hash", &self.script_hash)
            .field("max_ops", &self.max_ops)
            .finish()
    }
}

impl ScriptFormat {
    pub fn try_new(
        id: impl Into<String>,
        suffix: impl Into<String>,
        script_source: &str,
    ) -> VfsResult<Self> {
        let id = id.into();
        let display_name = id.clone();
        let suf = suffix.into();
        let suffixes = if suf.is_empty() { Vec::new() } else { vec![suf] };
        let max_ops = DEFAULT_MAX_SCRIPT_OPS;
        let ast = base_sandbox_engine(max_ops)
            .compile(script_source)
            .map_err(|e| {
                VfsError::new(
                    VfsErrorKind::InvalidPath,
                    format!("failed to compile unpack_script Rhai AST: {e}"),
                )
            })?;
        let script_hash = NodeKey::ROOT_SEED
            .derive_bytes(script_source.as_bytes())
            .as_u64();
        Ok(Self {
            id,
            display_name,
            suffixes,
            magics: Vec::new(),
            default_enabled: true,
            ast: Arc::new(ast),
            script_hash,
            max_ops,
        })
    }

    pub fn from_preset(preset: &ScriptPreset) -> Self {
        Self {
            id: preset.id.clone(),
            display_name: preset.name.clone(),
            suffixes: preset.suffixes.clone(),
            magics: preset.magics.clone(),
            default_enabled: true,
            ast: Arc::clone(&preset.ast),
            script_hash: preset.script_hash,
            max_ops: DEFAULT_MAX_SCRIPT_OPS,
        }
    }

    pub fn with_display_name(mut self, name: impl Into<String>) -> Self {
        self.display_name = name.into();
        self
    }

    pub fn with_suffixes<I, S>(mut self, suffixes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.suffixes = suffixes
            .into_iter()
            .map(Into::into)
            .filter(|s| !s.is_empty())
            .collect();
        self
    }

    pub fn with_magics(mut self, magics: Vec<Vec<u8>>) -> Self {
        self.magics = magics.into_iter().filter(|m| !m.is_empty()).collect();
        self
    }

    pub fn with_default_enabled(mut self, enabled: bool) -> Self {
        self.default_enabled = enabled;
        self
    }

    pub fn with_max_ops(mut self, max_ops: u64) -> Self {
        self.max_ops = max_ops.max(1_000);
        self
    }
}

fn file_stem_of(name: &str) -> &str {
    match name.rfind('.') {
        Some(idx) if idx > 0 => &name[..idx],
        _ => name,
    }
}

impl ArchiveFormat for ScriptFormat {
    fn id(&self) -> &str {
        &self.id
    }

    fn display_name(&self) -> &str {
        &self.display_name
    }

    fn default_enabled(&self) -> bool {
        self.default_enabled
    }

    fn default_suffixes(&self) -> Vec<String> {
        self.suffixes.clone()
    }

    fn matches_magic(&self, header: &[u8]) -> bool {
        self.magics
            .iter()
            .any(|magic| !magic.is_empty() && header.starts_with(magic))
    }

    fn options_tag(&self, opts: &ArchiveParseOpts) -> u64 {
        NodeKey::ROOT_SEED
            .derive_bytes(self.id.as_bytes())
            .derive(self.script_hash)
            .derive(opts.duplicate_policy.as_u64())
            .as_u64()
    }

    fn parse_toc(
        &self,
        input: ArchiveInput,
        opts: &ArchiveParseOpts,
        ctx: &IoCtx,
    ) -> MaybeAsync<VfsResult<Arc<dyn ArchiveToc>>> {
        let ast = Arc::clone(&self.ast);
        let script_hash = self.script_hash;
        let max_ops = self.max_ops;
        let dup = opts.duplicate_policy;
        let decode_pool = Arc::clone(&opts.decode_pool);
        let ctx = ctx.clone();
        let archive_name = input.name.to_string();
        let archive_stem = file_stem_of(&archive_name).to_string();
        let archive_size = input.size;
        let fingerprint = input.fingerprint;
        let plan = input.plan;
        let fallback_ts = input.timestamps;
        let siblings = input.siblings;

        MaybeAsync::pending(async move {
            let toc = blocking::unblock(move || -> VfsResult<ScriptToc> {
                ctx.cancel.check()?;
                let collector = Arc::new(Mutex::new(TocCollector::new(
                    archive_size,
                    dup,
                    fallback_ts,
                )));
                let engine = build_runtime_engine(
                    max_ops,
                    ctx.clone(),
                    archive_stem.clone(),
                    siblings,
                    Arc::clone(&collector),
                );
                let reader = BinaryReader::from_archive(plan, ctx.clone(), archive_size);
                let mut scope = Scope::new();
                scope.push("r", reader);
                scope.push_constant("archive_name", archive_name);
                scope.push_constant("archive_stem", archive_stem);
                scope.push_constant("archive_size", archive_size as i64);

                if let Err(err) = engine.run_ast_with_scope(&mut scope, &ast) {
                    if ctx.cancel.is_cancelled() {
                        return Err(VfsError::cancelled());
                    }
                    return Err(match err.as_ref() {
                        EvalAltResult::ErrorTooManyOperations(_) => VfsError::corrupt_archive(
                            format!(
                                "unpack_script exceeded max_ops ({max_ops}): possible infinite loop"
                            ),
                        ),
                        EvalAltResult::ErrorTerminated(val, _) if val.to_string() == "CANCELLED" => {
                            VfsError::cancelled()
                        }
                        other => VfsError::corrupt_archive(format!(
                            "unpack_script execution error: {other}"
                        )),
                    });
                }

                drop(scope);
                drop(engine);

                let inner = Arc::try_unwrap(collector)
                    .map_err(|_| {
                        VfsError::new(
                            VfsErrorKind::Io,
                            "collector still referenced after script exit",
                        )
                    })?
                    .into_inner();
                Ok(inner.finish(fingerprint, script_hash, decode_pool))
            })
            .await?;
            Ok(Arc::new(toc) as Arc<dyn ArchiveToc>)
        })
    }
}

#[cfg(feature = "graph")]
mod graph_binding {
    use std::path::PathBuf;

    use anymount_archive::{
        ArchivePool, DEFAULT_DECODE_BUDGET, DEFAULT_TOC_BUDGET, DetectMode, UnpackNode,
        duplicate_entry_param_descriptor,
    };
    use anymount_graph::{
        GraphError, GraphRegistry, NodeCategory, NodeDescriptor, NodeWiring, ParamDescriptor,
        ParamOption, PortModel, parse_byte_size, scope_tag_for,
    };
    use serde::Deserialize;

    use super::*;

    fn default_true() -> bool {
        true
    }

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct UnpackScriptParams {
        input: String,
        #[serde(default)]
        preset: Option<String>,
        #[serde(default)]
        suffix: Option<String>,
        #[serde(default)]
        suffixes: Option<Vec<String>>,
        #[serde(default)]
        match_case: bool,
        #[serde(default = "default_true")]
        recursive: bool,
        #[serde(default)]
        detect: DetectMode,
        #[serde(default)]
        script: Option<String>,
        #[serde(default)]
        script_file: Option<PathBuf>,
        #[serde(default)]
        toc_budget: Option<String>,
        #[serde(default)]
        decode_budget: Option<String>,
        #[serde(default)]
        max_ops: Option<u64>,
        #[serde(default)]
        duplicate_entry: DuplicateEntryPolicy,
    }

    struct ParsedUnpackScript {
        params: UnpackScriptParams,
        format: ScriptFormat,
        suffixes: Vec<String>,
        toc_budget: usize,
        decode_budget: usize,
    }

    /// Register the `"unpack_script"` operator factory using built-in script presets.
    pub fn register(registry: &mut GraphRegistry) {
        register_with_presets(registry, ScriptPresetRegistry::builtin().into_arc());
    }

    /// Register the `"unpack_script"` operator factory backed by `presets` (built-in + `<home>/scripts/`).
    pub fn register_with_presets(
        registry: &mut GraphRegistry,
        presets: Arc<ScriptPresetRegistry>,
    ) {
        let preset_options: Vec<ParamOption> = presets
            .list()
            .into_iter()
            .map(|p| {
                let sufs = p.suffixes.join(", ");
                let suffix_part = if sufs.is_empty() {
                    String::new()
                } else {
                    format!(" ({sufs})")
                };
                let tag = if p.origin.is_user() { " [user]" } else { "" };
                ParamOption::new(&p.id, format!("{}{suffix_part}{tag}", p.name))
            })
            .collect();

        let presets_for_parse = Arc::clone(&presets);
        registry
            .register_parsed_node(
                "unpack_script",
                move |id, p: UnpackScriptParams| {
                    let toc_budget = match p.toc_budget.as_deref() {
                        Some(s) => {
                            parse_byte_size(s).map_err(|d| GraphError::invalid_param(id, d))?
                                as usize
                        }
                        None => DEFAULT_TOC_BUDGET,
                    };
                    let decode_budget = match p.decode_budget.as_deref() {
                        Some(s) => {
                            parse_byte_size(s).map_err(|d| GraphError::invalid_param(id, d))?
                                as usize
                        }
                        None => DEFAULT_DECODE_BUDGET,
                    };

                    let source_count = usize::from(p.preset.is_some())
                        + usize::from(p.script.is_some())
                        + usize::from(p.script_file.is_some());
                    if source_count == 0 {
                        return Err(GraphError::invalid_param(
                            id,
                            "unpack_script requires one of 'preset', 'script' (inline), or 'script_file'",
                        ));
                    }
                    if source_count > 1 {
                        return Err(GraphError::invalid_param(
                            id,
                            "unpack_script accepts only one of 'preset', 'script', or 'script_file'",
                        ));
                    }

                    let mut format = if let Some(preset_id) = &p.preset {
                        let preset = presets_for_parse.get(preset_id).ok_or_else(|| {
                            let avail: Vec<&str> = presets_for_parse
                                .list()
                                .into_iter()
                                .map(|pr| pr.id.as_str())
                                .collect();
                            GraphError::invalid_param(
                                id,
                                format!(
                                    "unknown script preset '{preset_id}' (available: {})",
                                    avail.join(", ")
                                ),
                            )
                        })?;
                        ScriptFormat::from_preset(preset)
                    } else {
                        let src = match (&p.script, &p.script_file) {
                            (Some(s), None) => s.clone(),
                            (None, Some(path)) => std::fs::read_to_string(path).map_err(|e| {
                                GraphError::invalid_param(
                                    id,
                                    format!("failed to read script_file '{}': {e}", path.display()),
                                )
                            })?,
                            _ => unreachable!(),
                        };
                        let parsed_meta = parse_preset_source("custom", &src, PresetOrigin::Builtin)
                            .map_err(|e| GraphError::invalid_param(id, e))?;
                        ScriptFormat::from_preset(&parsed_meta).with_display_name("script")
                    };
                    format = format.with_max_ops(p.max_ops.unwrap_or(DEFAULT_MAX_SCRIPT_OPS));

                    if p.suffix.is_some() && p.suffixes.is_some() {
                        return Err(GraphError::invalid_param(
                            id,
                            "unpack_script accepts either 'suffix' or 'suffixes', not both",
                        ));
                    }
                    let suffixes = if let Some(list) = &p.suffixes {
                        if list.is_empty() || list.iter().any(String::is_empty) {
                            return Err(GraphError::invalid_param(
                                id,
                                "unpack_script.suffixes must contain non-empty strings",
                            ));
                        }
                        list.clone()
                    } else if let Some(single) = &p.suffix {
                        if single.is_empty() {
                            return Err(GraphError::invalid_param(
                                id,
                                "unpack_script.suffix must not be empty",
                            ));
                        }
                        vec![single.clone()]
                    } else {
                        format.default_suffixes()
                    };

                    if p.detect == DetectMode::Suffix && suffixes.is_empty() {
                        return Err(GraphError::invalid_param(
                            id,
                            "unpack_script requires 'suffix' (or a preset/header declaring @suffix)",
                        ));
                    }
                    if p.detect == DetectMode::Magic && format.magics.is_empty() {
                        return Err(GraphError::invalid_param(
                            id,
                            "unpack_script detect='magic' requires a preset or //! @magic header",
                        ));
                    }

                    let wiring = NodeWiring::single(&p.input);
                    Ok((
                        wiring,
                        ParsedUnpackScript {
                            params: p,
                            format,
                            suffixes,
                            toc_budget,
                            decode_budget,
                        },
                    ))
                },
                |ctx, parsed| {
                    let p = parsed.params;
                    let toc_pool = ctx.registry.get_or_init_observable(ctx.node_id, || {
                        ArchivePool::new(parsed.toc_budget, parsed.decode_budget)
                    });
                    let mut node = UnpackNode::new(
                        ctx.input(&p.input)?,
                        vec![Arc::new(parsed.format) as Arc<dyn ArchiveFormat>],
                        toc_pool,
                        scope_tag_for(ctx.node_id),
                    )
                    .with_match_case(p.match_case)
                    .with_recursive(p.recursive)
                    .with_detect_mode(p.detect)
                    .with_duplicate_policy(p.duplicate_entry);
                    if !parsed.suffixes.is_empty() {
                        node = node.with_suffixes(parsed.suffixes);
                    }
                    Ok(Arc::new(node))
                },
            )
            .describe_node(
                NodeDescriptor::new(
                    "unpack_script",
                    "Script Unpack",
                    NodeCategory::Operator,
                    PortModel::Single,
                    "Unpack custom archive containers via a preset or sandboxed Rhai TOC script.",
                )
                .params(vec![
                    ParamDescriptor::string("preset", "Script preset")
                        .placeholder("cri_afs2")
                        .description(
                            "Built-in or <home>/scripts/*.rhai preset (mutually exclusive with inline script / script_file).",
                        )
                        .options(preset_options),
                    ParamDescriptor::string("suffix", "Target suffix")
                        .placeholder(".pak (auto from preset)")
                        .description("Filename suffix to unpack; optional when using a preset with @suffix."),
                    ParamDescriptor::code("script", "Inline script")
                        .placeholder("// Rhai TOC extractor script — e.g. emit_slice(path, offset, len)")
                        .description("Inline Rhai script (mutually exclusive with preset / script_file)."),
                    ParamDescriptor::string("script_file", "Script file path")
                        .placeholder("scripts/unpack.rhai")
                        .description("Path to a .rhai file (mutually exclusive with preset / inline script)."),
                    ParamDescriptor::string_list("suffixes", "Multiple suffixes")
                        .advanced()
                        .placeholder(".awb, .acb")
                        .description("Match multiple suffixes (mutually exclusive with 'suffix')."),
                    ParamDescriptor::enum_param(
                        "detect",
                        "Detection mode",
                        "suffix",
                        vec![
                            ParamOption::new("suffix", "By suffix (fast)"),
                            ParamOption::new("magic", "By file header (@magic)"),
                        ],
                    )
                    .advanced(),
                    ParamDescriptor::boolean("recursive", "Unpack nested archives", true)
                        .advanced(),
                    ParamDescriptor::boolean("match_case", "Case-sensitive suffix", false)
                        .advanced(),
                    duplicate_entry_param_descriptor().advanced(),
                    ParamDescriptor::byte_size("toc_budget", "TOC budget")
                        .advanced()
                        .default_str("256 MiB")
                        .placeholder("256 MiB"),
                    ParamDescriptor::byte_size("decode_budget", "Decode / seek budget")
                        .advanced()
                        .default_str("128 MiB")
                        .placeholder("128 MiB"),
                    ParamDescriptor::integer("max_ops", "Max operations")
                        .advanced()
                        .default_int(DEFAULT_MAX_SCRIPT_OPS as i64)
                        .placeholder("5000000"),
                ]),
            );
    }
}

#[cfg(feature = "graph")]
pub use graph_binding::{register, register_with_presets};
