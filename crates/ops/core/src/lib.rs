//! Core pure-Rust VFS operators (`read_only`, `sub_tree`, `sub_range`, `xor`,
//! `filter`, `combine`, `overlay`, `name_sanitizer`) for AnyMount.

pub mod combine;
pub mod filter;
pub mod name_sanitizer;
pub mod overlay;
pub mod read_only;
pub mod sub_range;
pub mod sub_tree;
pub mod xor;

pub use combine::CombineNode;
pub use filter::FilterNode;
pub use name_sanitizer::{
    NameSanitizerConfig, NameSanitizerNode, SanitizeMode, SanitizeProfile,
};
pub use overlay::{CasePolicy, OverlayNode, OverlayState, WhiteoutMode};
pub use read_only::ReadOnlyNode;
pub use sub_range::SubRangeNode;
pub use sub_tree::SubTreeNode;
pub use xor::XorNode;

#[cfg(feature = "graph")]
mod graph_binding {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use anymount_core::{FsNode, LogicalRange, RangeLen, VfsPath};
    use anymount_graph::{
        BuildCtx, GraphError, GraphRegistry, NodeFactory, NodeWiring, decode_hex,
        deserialize_params, scope_tag_for, toml,
    };
    use serde::Deserialize;

    use super::*;

    // ---- read_only ----
    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ReadOnlyParams {
        input: String,
    }

    #[derive(Debug)]
    struct ReadOnlyFactory;

    impl NodeFactory for ReadOnlyFactory {
        fn kind(&self) -> &str {
            "read_only"
        }

        fn inspect(&self, node_id: &str, params: &toml::Table) -> Result<NodeWiring, GraphError> {
            let p: ReadOnlyParams = deserialize_params(node_id, params)?;
            Ok(NodeWiring::single(p.input))
        }

        fn build(
            &self,
            ctx: &BuildCtx<'_>,
            params: &toml::Table,
        ) -> Result<Arc<dyn FsNode>, GraphError> {
            let p: ReadOnlyParams = deserialize_params(ctx.node_id, params)?;
            Ok(Arc::new(ReadOnlyNode::new(ctx.input(&p.input)?)))
        }
    }

    // ---- sub_tree ----
    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct SubTreeParams {
        input: String,
        prefix: String,
    }

    #[derive(Debug)]
    struct SubTreeFactory;

    impl NodeFactory for SubTreeFactory {
        fn kind(&self) -> &str {
            "sub_tree"
        }

        fn inspect(&self, node_id: &str, params: &toml::Table) -> Result<NodeWiring, GraphError> {
            let p: SubTreeParams = deserialize_params(node_id, params)?;
            VfsPath::parse_posix(&p.prefix).map_err(|e| GraphError::InvalidParam {
                id: node_id.to_string(),
                detail: format!("invalid sub_tree prefix '{}': {e}", p.prefix),
            })?;
            Ok(NodeWiring::single(p.input))
        }

        fn build(
            &self,
            ctx: &BuildCtx<'_>,
            params: &toml::Table,
        ) -> Result<Arc<dyn FsNode>, GraphError> {
            let p: SubTreeParams = deserialize_params(ctx.node_id, params)?;
            let prefix = VfsPath::parse_posix(&p.prefix).map_err(|e| GraphError::InvalidParam {
                id: ctx.node_id.to_string(),
                detail: format!("invalid sub_tree prefix '{}': {e}", p.prefix),
            })?;
            Ok(Arc::new(SubTreeNode::new(
                ctx.input(&p.input)?,
                prefix,
                scope_tag_for(ctx.node_id),
            )))
        }
    }

    // ---- sub_range ----
    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct SubRangeParams {
        input: String,
        #[serde(default)]
        offset: u64,
        #[serde(default)]
        len: Option<u64>,
    }

    #[derive(Debug)]
    struct SubRangeFactory;

    impl NodeFactory for SubRangeFactory {
        fn kind(&self) -> &str {
            "sub_range"
        }

        fn inspect(&self, node_id: &str, params: &toml::Table) -> Result<NodeWiring, GraphError> {
            let p: SubRangeParams = deserialize_params(node_id, params)?;
            Ok(NodeWiring::single(p.input))
        }

        fn build(
            &self,
            ctx: &BuildCtx<'_>,
            params: &toml::Table,
        ) -> Result<Arc<dyn FsNode>, GraphError> {
            let p: SubRangeParams = deserialize_params(ctx.node_id, params)?;
            let slice = LogicalRange {
                base_offset: p.offset,
                len: match p.len {
                    Some(n) => RangeLen::Exact(n),
                    None => RangeLen::LiveToEof,
                },
            };
            Ok(Arc::new(SubRangeNode::new(
                ctx.input(&p.input)?,
                slice,
                scope_tag_for(ctx.node_id),
            )))
        }
    }

    // ---- xor ----
    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct XorParams {
        input: String,
        key_hex: String,
        #[serde(default)]
        suffix: Option<String>,
        #[serde(default)]
        match_case: bool,
    }

    #[derive(Debug)]
    struct XorFactory;

    impl NodeFactory for XorFactory {
        fn kind(&self) -> &str {
            "xor"
        }

        fn inspect(&self, node_id: &str, params: &toml::Table) -> Result<NodeWiring, GraphError> {
            let p: XorParams = deserialize_params(node_id, params)?;
            decode_hex(&p.key_hex).map_err(|detail| GraphError::InvalidParam {
                id: node_id.to_string(),
                detail,
            })?;
            Ok(NodeWiring::single(p.input))
        }

        fn build(
            &self,
            ctx: &BuildCtx<'_>,
            params: &toml::Table,
        ) -> Result<Arc<dyn FsNode>, GraphError> {
            let p: XorParams = deserialize_params(ctx.node_id, params)?;
            let key = decode_hex(&p.key_hex).map_err(|detail| GraphError::InvalidParam {
                id: ctx.node_id.to_string(),
                detail,
            })?;
            let node = XorNode::try_new(
                ctx.input(&p.input)?,
                Arc::from(key),
                scope_tag_for(ctx.node_id),
                p.suffix.map(Arc::from),
                p.match_case,
            )
            .map_err(|e| GraphError::InvalidParam {
                id: ctx.node_id.to_string(),
                detail: e.to_string(),
            })?;
            Ok(Arc::new(node))
        }
    }

    // ---- filter ----
    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct FilterParams {
        input: String,
        #[serde(default)]
        exclude_names: Vec<String>,
        #[serde(default)]
        exclude_suffixes: Vec<String>,
        #[serde(default)]
        ignore_os_junk: bool,
        #[serde(default)]
        case_sensitive: bool,
    }

    #[derive(Debug)]
    struct FilterFactory;

    impl NodeFactory for FilterFactory {
        fn kind(&self) -> &str {
            "filter"
        }

        fn inspect(&self, node_id: &str, params: &toml::Table) -> Result<NodeWiring, GraphError> {
            let p: FilterParams = deserialize_params(node_id, params)?;
            Ok(NodeWiring::single(p.input))
        }

        fn build(
            &self,
            ctx: &BuildCtx<'_>,
            params: &toml::Table,
        ) -> Result<Arc<dyn FsNode>, GraphError> {
            let p: FilterParams = deserialize_params(ctx.node_id, params)?;
            Ok(Arc::new(FilterNode::new(
                ctx.input(&p.input)?,
                p.exclude_names,
                p.exclude_suffixes,
                p.ignore_os_junk,
                p.case_sensitive,
            )))
        }
    }

    // ---- combine ----
    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct CombineParams {
        mounts: BTreeMap<String, String>,
    }

    #[derive(Debug)]
    struct CombineFactory;

    impl NodeFactory for CombineFactory {
        fn kind(&self) -> &str {
            "combine"
        }

        fn inspect(&self, node_id: &str, params: &toml::Table) -> Result<NodeWiring, GraphError> {
            let p: CombineParams = deserialize_params(node_id, params)?;
            if p.mounts.is_empty() {
                return Err(GraphError::InvalidParam {
                    id: node_id.to_string(),
                    detail: "combine.mounts must contain at least one mount entry".to_string(),
                });
            }
            for prefix in p.mounts.keys() {
                VfsPath::parse_posix(prefix).map_err(|e| GraphError::InvalidParam {
                    id: node_id.to_string(),
                    detail: format!("invalid combine mount path '{prefix}': {e}"),
                })?;
            }
            Ok(NodeWiring {
                inputs: p.mounts.values().cloned().collect(),
                exclusive_inputs: Vec::new(),
            })
        }

        fn build(
            &self,
            ctx: &BuildCtx<'_>,
            params: &toml::Table,
        ) -> Result<Arc<dyn FsNode>, GraphError> {
            let p: CombineParams = deserialize_params(ctx.node_id, params)?;
            let mut entries = Vec::with_capacity(p.mounts.len());
            for (prefix_str, target_id) in p.mounts {
                let prefix =
                    VfsPath::parse_posix(&prefix_str).map_err(|e| GraphError::InvalidParam {
                        id: ctx.node_id.to_string(),
                        detail: format!("invalid combine mount path '{prefix_str}': {e}"),
                    })?;
                let branch_tag = scope_tag_for(&format!("{}:{prefix_str}", ctx.node_id));
                entries.push((prefix, ctx.input(&target_id)?, branch_tag));
            }
            let node = CombineNode::try_new(entries, scope_tag_for(ctx.node_id)).map_err(|e| {
                GraphError::InvalidParam {
                    id: ctx.node_id.to_string(),
                    detail: e.to_string(),
                }
            })?;
            Ok(Arc::new(node))
        }
    }

    // ---- overlay ----
    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct OverlayParams {
        #[serde(default)]
        layers: Vec<String>,
        #[serde(default)]
        upper: Option<String>,
        #[serde(default)]
        whiteout: WhiteoutMode,
        #[serde(default)]
        case_policy: CasePolicy,
    }

    #[derive(Debug)]
    struct OverlayFactory;

    impl NodeFactory for OverlayFactory {
        fn kind(&self) -> &str {
            "overlay"
        }

        fn inspect(&self, node_id: &str, params: &toml::Table) -> Result<NodeWiring, GraphError> {
            let p: OverlayParams = deserialize_params(node_id, params)?;
            if p.layers.is_empty() && p.upper.is_none() {
                return Err(GraphError::InvalidParam {
                    id: node_id.to_string(),
                    detail: "overlay requires at least one layer or an upper node".to_string(),
                });
            }
            let mut inputs = p.layers;
            let mut exclusive_inputs = Vec::new();
            if let Some(u) = p.upper {
                inputs.push(u.clone());
                exclusive_inputs.push(u);
            }
            Ok(NodeWiring {
                inputs,
                exclusive_inputs,
            })
        }

        fn build(
            &self,
            ctx: &BuildCtx<'_>,
            params: &toml::Table,
        ) -> Result<Arc<dyn FsNode>, GraphError> {
            let p: OverlayParams = deserialize_params(ctx.node_id, params)?;
            let mut layers = Vec::with_capacity(p.layers.len());
            for lid in &p.layers {
                layers.push(ctx.input(lid)?);
            }
            let upper = match &p.upper {
                Some(uid) => Some(ctx.input(uid)?),
                None => None,
            };
            let state = ctx
                .registry
                .get_or_init_arc(ctx.node_id, OverlayState::new);
            let node = OverlayNode::try_new(
                layers,
                upper,
                state,
                p.whiteout,
                p.case_policy,
                scope_tag_for(ctx.node_id),
            )
            .map_err(|e| GraphError::InvalidParam {
                id: ctx.node_id.to_string(),
                detail: e.to_string(),
            })?;
            Ok(Arc::new(node))
        }
    }

    // ---- name_sanitizer ----
    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct NameSanitizerParams {
        input: String,
        #[serde(default)]
        profile: SanitizeProfile,
        #[serde(default)]
        mode: SanitizeMode,
        #[serde(default)]
        disambiguate_case: bool,
        #[serde(default)]
        max_segment_len: Option<usize>,
    }

    fn build_sanitizer_config(
        id: &str,
        p: &NameSanitizerParams,
    ) -> Result<NameSanitizerConfig, GraphError> {
        let max_segment_len = p
            .max_segment_len
            .unwrap_or(name_sanitizer::DEFAULT_MAX_SEGMENT_LEN);
        if max_segment_len < name_sanitizer::MIN_SEGMENT_LEN {
            return Err(GraphError::InvalidParam {
                id: id.to_string(),
                detail: format!(
                    "name_sanitizer.max_segment_len must be >= {}",
                    name_sanitizer::MIN_SEGMENT_LEN
                ),
            });
        }
        Ok(NameSanitizerConfig {
            profile: p.profile,
            mode: p.mode,
            disambiguate_case: p.disambiguate_case,
            max_segment_len,
        })
    }

    #[derive(Debug)]
    struct NameSanitizerFactory;

    impl NodeFactory for NameSanitizerFactory {
        fn kind(&self) -> &str {
            "name_sanitizer"
        }

        fn inspect(&self, node_id: &str, params: &toml::Table) -> Result<NodeWiring, GraphError> {
            let p: NameSanitizerParams = deserialize_params(node_id, params)?;
            build_sanitizer_config(node_id, &p)?;
            Ok(NodeWiring::single(p.input))
        }

        fn build(
            &self,
            ctx: &BuildCtx<'_>,
            params: &toml::Table,
        ) -> Result<Arc<dyn FsNode>, GraphError> {
            let p: NameSanitizerParams = deserialize_params(ctx.node_id, params)?;
            let cfg = build_sanitizer_config(ctx.node_id, &p)?;
            Ok(Arc::new(NameSanitizerNode::new(
                ctx.input(&p.input)?,
                cfg,
                scope_tag_for(ctx.node_id),
            )))
        }
    }

    /// Register all core built-in operator factories (`read_only`, `sub_tree`, `sub_range`,
    /// `xor`, `filter`, `combine`, `overlay`, `name_sanitizer`) into `registry`.
    pub fn register(registry: &mut GraphRegistry) {
        registry
            .register_node(ReadOnlyFactory)
            .register_node(SubTreeFactory)
            .register_node(SubRangeFactory)
            .register_node(XorFactory)
            .register_node(FilterFactory)
            .register_node(CombineFactory)
            .register_node(OverlayFactory)
            .register_node(NameSanitizerFactory);
    }
}

#[cfg(feature = "graph")]
pub use graph_binding::register;
