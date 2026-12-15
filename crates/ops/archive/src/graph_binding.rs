//! `anymount-graph` factory registration for the fused `"unpack"` operator.

use std::sync::Arc;

use anymount_encoding::FilenameEncoding;
use anymount_graph::{GraphError, GraphRegistry, NodeWiring, parse_byte_size, scope_tag_for};
use serde::Deserialize;

use crate::{
    ArchiveFormat, ArchivePool, ArchiveRegistry, DEFAULT_DECODE_BUDGET,
    DEFAULT_DECODE_MEMORY_LIMIT, DEFAULT_TOC_BUDGET, DetectMode, DuplicateEntryPolicy, UnpackNode,
};

fn default_true() -> bool {
    true
}

fn default_encoding() -> String {
    "auto".to_string()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UnpackParams {
    input: String,
    #[serde(default)]
    formats: Option<Vec<String>>,
    #[serde(default)]
    suffixes: Option<Vec<String>>,
    #[serde(default)]
    match_case: bool,
    #[serde(default = "default_true")]
    recursive: bool,
    #[serde(default)]
    detect: DetectMode,
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    duplicate_entry: DuplicateEntryPolicy,
    #[serde(default = "default_encoding")]
    encoding: String,
    #[serde(default)]
    toc_budget: Option<String>,
    #[serde(default)]
    decode_budget: Option<String>,
    #[serde(default)]
    memory_limit: Option<String>,
}

struct ParsedUnpack {
    params: UnpackParams,
    formats: Vec<Arc<dyn ArchiveFormat>>,
    encoding: FilenameEncoding,
    toc_budget: usize,
    decode_budget: usize,
    memory_limit_bytes: u64,
}

fn parse_opt_size(id: &str, raw: Option<&str>, default: u64) -> Result<u64, GraphError> {
    match raw {
        Some(s) => parse_byte_size(s).map_err(|d| GraphError::invalid_param(id, d)),
        None => Ok(default),
    }
}

/// Register the fused `"unpack"` operator factory backed by `archives` into `registry`.
pub fn register(registry: &mut GraphRegistry, archives: ArchiveRegistry) {
    registry.register_parsed_node(
        "unpack",
        move |id, p: UnpackParams| {
            let formats = match &p.formats {
                Some(requested) => {
                    if requested.is_empty() {
                        return Err(GraphError::invalid_param(id, "unpack.formats must not be empty"));
                    }
                    requested
                        .iter()
                        .map(|fmt_id| {
                            archives.get(fmt_id).cloned().ok_or_else(|| {
                                GraphError::invalid_param(
                                    id,
                                    format!(
                                        "unknown or disabled archive format '{fmt_id}' (registered: {})",
                                        archives.format_ids().join(", ")
                                    ),
                                )
                            })
                        })
                        .collect::<Result<Vec<_>, _>>()?
                }
                None => {
                    let all = archives.all_formats();
                    if all.is_empty() {
                        return Err(GraphError::invalid_param(
                            id,
                            "no archive formats are registered in ArchiveRegistry",
                        ));
                    }
                    all
                }
            };

            if let Some(sufs) = &p.suffixes
                && (sufs.is_empty() || sufs.iter().any(String::is_empty))
            {
                return Err(GraphError::invalid_param(
                    id,
                    "unpack.suffixes must contain non-empty suffix strings",
                ));
            }

            let encoding = FilenameEncoding::parse(&p.encoding)
                .map_err(|e| GraphError::invalid_param(id, e.to_string()))?;
            let toc_budget = parse_opt_size(id, p.toc_budget.as_deref(), DEFAULT_TOC_BUDGET as u64)? as usize;
            let decode_budget =
                parse_opt_size(id, p.decode_budget.as_deref(), DEFAULT_DECODE_BUDGET as u64)? as usize;
            let memory_limit_bytes =
                parse_opt_size(id, p.memory_limit.as_deref(), DEFAULT_DECODE_MEMORY_LIMIT)?;

            let wiring = NodeWiring::single(&p.input);
            Ok((
                wiring,
                ParsedUnpack {
                    params: p,
                    formats,
                    encoding,
                    toc_budget,
                    decode_budget,
                    memory_limit_bytes,
                },
            ))
        },
        |ctx, parsed| {
            let p = parsed.params;
            let pool = ctx.registry.get_or_init_arc(ctx.node_id, || {
                ArchivePool::new(parsed.toc_budget, parsed.decode_budget)
            });
            let mut node = UnpackNode::new(
                ctx.input(&p.input)?,
                parsed.formats,
                pool,
                scope_tag_for(ctx.node_id),
            )
            .with_match_case(p.match_case)
            .with_recursive(p.recursive)
            .with_detect_mode(p.detect)
            .with_duplicate_policy(p.duplicate_entry)
            .with_encoding(parsed.encoding)
            .with_password(p.password.as_deref())
            .with_memory_limit_bytes(parsed.memory_limit_bytes);
            if let Some(sufs) = p.suffixes {
                node = node.with_suffixes(sufs);
            }
            Ok(Arc::new(node))
        },
    );
}
