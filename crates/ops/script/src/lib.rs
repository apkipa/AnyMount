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
mod reader;
mod rhai_api;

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
    suffix: String,
    ast: Arc<AST>,
    script_hash: u64,
    max_ops: u64,
}

impl fmt::Debug for ScriptFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScriptFormat")
            .field("id", &self.id)
            .field("suffix", &self.suffix)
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
            id: id.into(),
            suffix: suffix.into(),
            ast: Arc::new(ast),
            script_hash,
            max_ops,
        })
    }

    pub fn with_max_ops(mut self, max_ops: u64) -> Self {
        self.max_ops = max_ops.max(1_000);
        self
    }
}

impl ArchiveFormat for ScriptFormat {
    fn id(&self) -> &str {
        &self.id
    }

    fn default_suffixes(&self) -> Vec<String> {
        vec![self.suffix.clone()]
    }

    fn matches_magic(&self, _header: &[u8]) -> bool {
        false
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
        let archive_size = input.size;
        let fingerprint = input.fingerprint;
        let plan = input.plan;
        let fallback_ts = input.timestamps;

        MaybeAsync::pending(async move {
            let toc = blocking::unblock(move || -> VfsResult<ScriptToc> {
                ctx.cancel.check()?;
                let collector = Arc::new(Mutex::new(TocCollector::new(
                    archive_size,
                    dup,
                    fallback_ts,
                )));
                let engine = build_runtime_engine(max_ops, ctx.clone(), Arc::clone(&collector));
                let reader = BinaryReader::from_archive(plan, ctx.clone(), archive_size);
                let mut scope = Scope::new();
                scope.push("r", reader);
                scope.push_constant("archive_name", archive_name);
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
        ArchivePool, DEFAULT_DECODE_BUDGET, DEFAULT_TOC_BUDGET, UnpackNode,
        duplicate_entry_param_descriptor,
    };
    use anymount_graph::{
        GraphError, GraphRegistry, NodeCategory, NodeDescriptor, NodeWiring, ParamDescriptor,
        PortModel, parse_byte_size, scope_tag_for,
    };
    use serde::Deserialize;

    use super::*;

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct UnpackScriptParams {
        input: String,
        suffix: String,
        #[serde(default)]
        match_case: bool,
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

    /// Register the `"unpack_script"` (QuickBMS-model Rhai) operator factory into `registry`.
    pub fn register(registry: &mut GraphRegistry) {
        registry
            .register_parsed_node(
                "unpack_script",
                |id, p: UnpackScriptParams| {
                    if p.suffix.is_empty() {
                        return Err(GraphError::invalid_param(
                            id,
                            "unpack_script.suffix must not be empty",
                        ));
                    }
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
                    let src = match (&p.script, &p.script_file) {
                        (Some(s), None) => s.clone(),
                        (None, Some(path)) => std::fs::read_to_string(path).map_err(|e| {
                            GraphError::invalid_param(
                                id,
                                format!("failed to read script_file '{}': {e}", path.display()),
                            )
                        })?,
                        (Some(_), Some(_)) => {
                            return Err(GraphError::invalid_param(
                                id,
                                "unpack_script accepts either 'script' or 'script_file', not both",
                            ));
                        }
                        (None, None) => {
                            return Err(GraphError::invalid_param(
                                id,
                                "unpack_script requires either 'script' (inline) or 'script_file'",
                            ));
                        }
                    };
                    let format = ScriptFormat::try_new("script", &p.suffix, &src)
                        .map_err(|e| GraphError::invalid_param(id, e.to_string()))?
                        .with_max_ops(p.max_ops.unwrap_or(DEFAULT_MAX_SCRIPT_OPS));
                    let wiring = NodeWiring::single(&p.input);
                    Ok((wiring, (p, format, toc_budget, decode_budget)))
                },
                |ctx, (p, format, toc_budget, decode_budget)| {
                    let toc_pool = ctx.registry.get_or_init_observable(ctx.node_id, || {
                        ArchivePool::new(toc_budget, decode_budget)
                    });
                    let node = UnpackNode::new(
                        ctx.input(&p.input)?,
                        vec![Arc::new(format) as Arc<dyn ArchiveFormat>],
                        toc_pool,
                        scope_tag_for(ctx.node_id),
                    )
                    .with_suffixes([p.suffix])
                    .with_match_case(p.match_case)
                    .with_duplicate_policy(p.duplicate_entry);
                    Ok(Arc::new(node))
                },
            )
            .describe_node(
                NodeDescriptor::new(
                    "unpack_script",
                    "Script Unpack",
                    NodeCategory::Operator,
                    PortModel::Single,
                    "Unpack custom archive containers via a sandboxed Rhai TOC script.",
                )
                .params(vec![
                    ParamDescriptor::string("suffix", "Target suffix")
                        .required()
                        .placeholder(".pak"),
                    ParamDescriptor::code("script", "Inline script")
                        .placeholder("// Rhai TOC extractor script")
                        .description("Provide either inline 'script' or 'script_file'."),
                    ParamDescriptor::string("script_file", "Script file path")
                        .placeholder("scripts/unpack.rhai")
                        .description("Path to a .rhai file (mutually exclusive with inline script)."),
                    ParamDescriptor::boolean("match_case", "Case-sensitive suffix", false),
                    ParamDescriptor::byte_size("toc_budget", "TOC budget")
                        .default_str("64 MiB")
                        .placeholder("64 MiB"),
                    ParamDescriptor::byte_size("decode_budget", "Decode / seek budget")
                        .default_str("128 MiB")
                        .placeholder("128 MiB"),
                    ParamDescriptor::integer("max_ops", "Max operations")
                        .default_int(DEFAULT_MAX_SCRIPT_OPS as i64)
                        .placeholder("5000000"),
                    duplicate_entry_param_descriptor(),
                ]),
            );
    }
}

#[cfg(feature = "graph")]
pub use graph_binding::register;
