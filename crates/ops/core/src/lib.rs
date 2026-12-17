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
pub use filter::{FilterNode, FilterRulePatch, FilterRules};
pub use name_sanitizer::{
    NameSanitizerConfig, NameSanitizerNode, SanitizeMode, SanitizeProfile,
};
pub use overlay::{CasePolicy, OverlayNode, OverlayState, WhiteoutMode};
pub use read_only::ReadOnlyNode;
pub use sub_range::SubRangeNode;
pub use sub_tree::SubTreeNode;
pub use xor::{XorNode, XorPolicy, XorPolicyPatch};

#[cfg(feature = "graph")]
mod graph_binding {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use anymount_core::{LogicalRange, PathMatcherSpec, PathRule, RangeLen, StringOrVec, VfsPath};
    use anymount_graph::{
        GraphError, GraphRegistry, NodeCategory, NodeDescriptor, NodeMetric, NodeMetrics,
        NodeWiring, ParamDescriptor, ParamOption, PortModel, decode_hex, scope_tag_for,
    };
    use serde::Deserialize;

    use super::*;

    impl NodeMetrics for OverlayState {
        fn snapshot_metrics(&self) -> Vec<NodeMetric> {
            let (whiteouts, opaque_dirs, origin_keys, staged_commits) = self.stats_snapshot();
            vec![
                NodeMetric::count("whiteouts", "Whiteouts", whiteouts as u64),
                NodeMetric::count("opaque_dirs", "Opaque dirs", opaque_dirs as u64),
                NodeMetric::count("origin_keys", "Copy-up origins", origin_keys as u64),
                NodeMetric::count("staged_commits", "Staged writes", staged_commits),
            ]
        }
    }

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ReadOnlyParams {
        input: String,
    }

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct SubTreeParams {
        input: String,
        prefix: String,
    }

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct SubRangeParams {
        input: String,
        #[serde(default)]
        offset: u64,
        #[serde(default)]
        len: Option<u64>,
    }

    fn default_true() -> bool {
        true
    }

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct XorRuleParams {
        #[serde(default, rename = "match")]
        match_globs: StringOrVec,
        #[serde(default)]
        regex: StringOrVec,
        #[serde(default)]
        case_sensitive: Option<bool>,
        #[serde(default)]
        enabled: Option<bool>,
        #[serde(default)]
        key_hex: Option<String>,
    }

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct XorParams {
        input: String,
        #[serde(default = "default_true")]
        enabled: bool,
        #[serde(default)]
        key_hex: Option<String>,
        #[serde(default)]
        suffix: Option<String>,
        #[serde(default)]
        match_case: bool,
        #[serde(default)]
        rules: Vec<XorRuleParams>,
    }

    struct ParsedXorRule {
        matcher: PathMatcherSpec,
        enabled: Option<bool>,
        key: Option<Arc<[u8]>>,
    }

    struct ParsedXor {
        input: String,
        enabled: bool,
        base_key: Option<Arc<[u8]>>,
        suffix: Option<Arc<str>>,
        match_case: bool,
        rules: Vec<ParsedXorRule>,
    }

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct FilterRuleParams {
        #[serde(default, rename = "match")]
        match_globs: StringOrVec,
        #[serde(default)]
        regex: StringOrVec,
        #[serde(default)]
        case_sensitive: Option<bool>,
        allow: bool,
    }

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct FilterParams {
        input: String,
        #[serde(default)]
        default_allow: Option<bool>,
        #[serde(default)]
        rules: Vec<FilterRuleParams>,
        #[serde(default)]
        exclude_names: Vec<String>,
        #[serde(default)]
        exclude_suffixes: Vec<String>,
        #[serde(default)]
        exclude_globs: Vec<String>,
        #[serde(default)]
        include_globs: Vec<String>,
        #[serde(default)]
        exclude_regex: Vec<String>,
        #[serde(default)]
        include_regex: Vec<String>,
        #[serde(default)]
        ignore_os_junk: bool,
        #[serde(default)]
        case_sensitive: Option<bool>,
    }

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct CombineParams {
        mounts: BTreeMap<String, String>,
    }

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

    /// Register all core built-in operator factories (`read_only`, `sub_tree`, `sub_range`,
    /// `xor`, `filter`, `combine`, `overlay`, `name_sanitizer`) into `registry`.
    pub fn register(registry: &mut GraphRegistry) {
        registry
            .register_typed_node(
                "read_only",
                |_, p: &ReadOnlyParams| Ok(NodeWiring::single(&p.input)),
                |ctx, p| Ok(Arc::new(ReadOnlyNode::new(ctx.input(&p.input)?))),
            )
            .describe_node(NodeDescriptor::new(
                "read_only",
                "Read-Only Guard",
                NodeCategory::Operator,
                PortModel::Single,
                "Block all mutations while passing reads straight through.",
            ))
            .register_parsed_node(
                "sub_tree",
                |id, p: SubTreeParams| {
                    let prefix = VfsPath::parse_posix(&p.prefix).map_err(|e| {
                        GraphError::invalid_param(
                            id,
                            format!("invalid sub_tree prefix '{}': {e}", p.prefix),
                        )
                    })?;
                    Ok((NodeWiring::single(&p.input), (p.input, prefix)))
                },
                |ctx, (input, prefix)| {
                    Ok(Arc::new(SubTreeNode::new(
                        ctx.input(&input)?,
                        prefix,
                        scope_tag_for(ctx.node_id),
                    )))
                },
            )
            .describe_node(
                NodeDescriptor::new(
                    "sub_tree",
                    "Subtree",
                    NodeCategory::Operator,
                    PortModel::Single,
                    "Re-root a VFS at a nested subdirectory prefix.",
                )
                .params(vec![
                    ParamDescriptor::string("prefix", "Directory prefix")
                        .required()
                        .placeholder("/assets"),
                ]),
            )
            .register_typed_node(
                "sub_range",
                |_, p: &SubRangeParams| Ok(NodeWiring::single(&p.input)),
                |ctx, p| {
                    let slice = LogicalRange {
                        base_offset: p.offset,
                        len: p.len.map_or(RangeLen::LiveToEof, RangeLen::Exact),
                    };
                    Ok(Arc::new(SubRangeNode::new(
                        ctx.input(&p.input)?,
                        slice,
                        scope_tag_for(ctx.node_id),
                    )))
                },
            )
            .describe_node(
                NodeDescriptor::new(
                    "sub_range",
                    "Byte Slice",
                    NodeCategory::Operator,
                    PortModel::Single,
                    "Expose a byte offset/length window of every file.",
                )
                .params(vec![
                    ParamDescriptor::integer("offset", "Start offset (bytes)").default_int(0),
                    ParamDescriptor::integer("len", "Length (optional)").placeholder("To EOF"),
                ]),
            )
            .register_parsed_node(
                "xor",
                |id, p: XorParams| {
                    let base_key = match &p.key_hex {
                        Some(hex) if !hex.trim().is_empty() => Some(Arc::<[u8]>::from(
                            decode_hex(hex).map_err(|d| GraphError::invalid_param(id, d))?,
                        )),
                        _ => None,
                    };
                    if base_key.is_none() && p.rules.is_empty() {
                        return Err(GraphError::invalid_param(
                            id,
                            "xor requires 'key_hex' (or at least one rule in [[nodes.<id>.rules]])",
                        ));
                    }
                    let mut parsed_rules = Vec::with_capacity(p.rules.len());
                    for (idx, r) in p.rules.into_iter().enumerate() {
                        let matcher = PathMatcherSpec::from_parts(
                            r.match_globs.into_vec(),
                            r.regex.into_vec(),
                            r.case_sensitive,
                        );
                        matcher.validate().map_err(|e| {
                            GraphError::invalid_param(id, format!("rules[{idx}]: {e}"))
                        })?;
                        let r_key = match &r.key_hex {
                            Some(hex) if !hex.trim().is_empty() => Some(Arc::<[u8]>::from(
                                decode_hex(hex).map_err(|d| {
                                    GraphError::invalid_param(id, format!("rules[{idx}]: {d}"))
                                })?,
                            )),
                            _ => None,
                        };
                        parsed_rules.push(ParsedXorRule {
                            matcher,
                            enabled: r.enabled,
                            key: r_key,
                        });
                    }
                    let wiring = NodeWiring::single(&p.input);
                    Ok((
                        wiring,
                        ParsedXor {
                            input: p.input,
                            enabled: p.enabled,
                            base_key,
                            suffix: p.suffix.map(Arc::from),
                            match_case: p.match_case,
                            rules: parsed_rules,
                        },
                    ))
                },
                |ctx, parsed| {
                    let scope_tag = scope_tag_for(ctx.node_id);
                    let mut rules = Vec::with_capacity(parsed.rules.len());
                    for rule in parsed.rules {
                        let patch = XorPolicyPatch::from_key(rule.enabled, rule.key, scope_tag)
                            .map_err(|e| GraphError::invalid_param(ctx.node_id, e.to_string()))?;
                        rules.push(PathRule {
                            matcher: rule.matcher,
                            patch,
                        });
                    }
                    let node = XorNode::try_new_with_rules(
                        ctx.input(&parsed.input)?,
                        parsed.enabled,
                        parsed.base_key,
                        scope_tag,
                        parsed.suffix,
                        parsed.match_case,
                        rules,
                    )
                    .map_err(|e| GraphError::invalid_param(ctx.node_id, e))?;
                    Ok(Arc::new(node))
                },
            )
            .describe_node(
                NodeDescriptor::new(
                    "xor",
                    "XOR Transform",
                    NodeCategory::Operator,
                    PortModel::Single,
                    "Apply repeating hex XOR key to file contents on the fly (supports per-path rules).",
                )
                .params(vec![
                    ParamDescriptor::string("key_hex", "Key (hex)")
                        .placeholder("deadbeef or ${env:XOR_KEY}")
                        .description("Default repeating hex XOR key (optional when per-path rules supply keys)."),
                    ParamDescriptor::string("suffix", "Only match suffix").placeholder(".enc"),
                    ParamDescriptor::boolean("match_case", "Case-sensitive suffix", false),
                    ParamDescriptor::boolean("enabled", "Enabled by default", true).advanced(),
                ]),
            )
            .register_parsed_node(
                "filter",
                |id, p: FilterParams| {
                    let mut ordered_rules = Vec::with_capacity(p.rules.len());
                    for (idx, r) in p.rules.into_iter().enumerate() {
                        let matcher = PathMatcherSpec::from_parts(
                            r.match_globs.into_vec(),
                            r.regex.into_vec(),
                            r.case_sensitive,
                        );
                        matcher.validate().map_err(|e| {
                            GraphError::invalid_param(id, format!("rules[{idx}]: {e}"))
                        })?;
                        ordered_rules.push(PathRule {
                            matcher,
                            patch: FilterRulePatch { allow: r.allow },
                        });
                    }
                    let rules = FilterRules {
                        default_allow: p.default_allow,
                        rules: ordered_rules,
                        exclude_names: p.exclude_names,
                        exclude_suffixes: p.exclude_suffixes,
                        exclude_globs: p.exclude_globs,
                        include_globs: p.include_globs,
                        exclude_regex: p.exclude_regex,
                        include_regex: p.include_regex,
                        ignore_os_junk: p.ignore_os_junk,
                        case_sensitive: p.case_sensitive,
                    };
                    // Validate globs & regexes upfront during graph validation!
                    FilterNode::validate_rules(&rules)
                        .map_err(|detail| GraphError::invalid_param(id, detail))?;
                    Ok((NodeWiring::single(&p.input), (p.input, rules)))
                },
                |ctx, (input, rules)| {
                    let node = FilterNode::try_from_rules(ctx.input(&input)?, rules)
                        .map_err(|detail| GraphError::invalid_param(ctx.node_id, detail))?;
                    Ok(Arc::new(node))
                },
            )
            .describe_node(
                NodeDescriptor::new(
                    "filter",
                    "Filter",
                    NodeCategory::Operator,
                    PortModel::Single,
                    "Include or hide paths using standard .gitignore-style globs, regex, or ordered rules.",
                )
                .params(vec![
                    ParamDescriptor::string_list("include_globs", "Include globs")
                        .placeholder("/Music/, *.flac")
                        .description("Whitelist: only matching paths are visible (leading '/' anchors to root; trailing '/' matches dir + subtree)."),
                    ParamDescriptor::string_list("include_regex", "Include regex")
                        .placeholder(r"^/assets/.*\.png$"),
                    ParamDescriptor::string_list("exclude_globs", "Exclude globs")
                        .placeholder("/build/, *.tmp"),
                    ParamDescriptor::string_list("exclude_regex", "Exclude regex")
                        .placeholder(r"/temp_, \.bak$"),
                    ParamDescriptor::string_list("exclude_names", "Exclude exact names")
                        .placeholder(".git, Thumbs.db"),
                    ParamDescriptor::string_list("exclude_suffixes", "Exclude suffixes")
                        .placeholder(".tmp, .bak"),
                    ParamDescriptor::boolean(
                        "ignore_os_junk",
                        "Hide OS junk (.DS_Store, Thumbs.db)",
                        false,
                    ),
                    ParamDescriptor::boolean("case_sensitive", "Case-sensitive match", false)
                        .advanced()
                        .description("Optional override; omit in TOML to inherit upstream case semantics."),
                ]),
            )
            .register_parsed_node(
                "combine",
                |id, p: CombineParams| {
                    if p.mounts.is_empty() {
                        return Err(GraphError::invalid_param(
                            id,
                            "combine.mounts must contain at least one mount entry",
                        ));
                    }
                    let mut parsed = Vec::with_capacity(p.mounts.len());
                    let mut inputs = Vec::with_capacity(p.mounts.len());
                    for (prefix_str, target_id) in p.mounts {
                        let prefix = VfsPath::parse_posix(&prefix_str).map_err(|e| {
                            GraphError::invalid_param(
                                id,
                                format!("invalid combine mount path '{prefix_str}': {e}"),
                            )
                        })?;
                        inputs.push(target_id.clone());
                        parsed.push((prefix_str, prefix, target_id));
                    }
                    Ok((
                        NodeWiring {
                            inputs,
                            exclusive_inputs: Vec::new(),
                        },
                        parsed,
                    ))
                },
                |ctx, parsed| {
                    let mut entries = Vec::with_capacity(parsed.len());
                    for (prefix_str, prefix, target_id) in parsed {
                        let branch_tag = scope_tag_for(&format!("{}:{prefix_str}", ctx.node_id));
                        entries.push((prefix, ctx.input(&target_id)?, branch_tag));
                    }
                    let node = CombineNode::try_new(entries, scope_tag_for(ctx.node_id))
                        .map_err(|e| GraphError::invalid_param(ctx.node_id, e.to_string()))?;
                    Ok(Arc::new(node))
                },
            )
            .describe_node(NodeDescriptor::new(
                "combine",
                "Combine",
                NodeCategory::Operator,
                PortModel::Combine,
                "Assemble multiple VFS trees under custom virtual subdirectories.",
            ))
            .register_typed_node(
                "overlay",
                |id, p: &OverlayParams| {
                    if p.layers.is_empty() && p.upper.is_none() {
                        return Err(GraphError::invalid_param(
                            id,
                            "overlay requires at least one layer or an upper node",
                        ));
                    }
                    let mut inputs = p.layers.clone();
                    let mut exclusive_inputs = Vec::new();
                    if let Some(u) = &p.upper {
                        inputs.push(u.clone());
                        exclusive_inputs.push(u.clone());
                    }
                    Ok(NodeWiring {
                        inputs,
                        exclusive_inputs,
                    })
                },
                |ctx, p| {
                    let layers = p
                        .layers
                        .iter()
                        .map(|lid| ctx.input(lid))
                        .collect::<Result<Vec<_>, _>>()?;
                    let upper = p.upper.as_deref().map(|uid| ctx.input(uid)).transpose()?;
                    let state = ctx
                        .registry
                        .get_or_init_observable(ctx.node_id, OverlayState::new);
                    let node = OverlayNode::try_new(
                        layers,
                        upper,
                        state,
                        p.whiteout,
                        p.case_policy,
                        scope_tag_for(ctx.node_id),
                    )
                    .map_err(|e| GraphError::invalid_param(ctx.node_id, e.to_string()))?;
                    Ok(Arc::new(node))
                },
            )
            .describe_node(
                NodeDescriptor::new(
                    "overlay",
                    "Overlay",
                    NodeCategory::Operator,
                    PortModel::Overlay,
                    "Stack read-only lower layers with an optional writable upper layer.",
                )
                .params(vec![
                    ParamDescriptor::enum_param(
                        "whiteout",
                        "Whiteout mode",
                        "memory",
                        vec![
                            ParamOption::new("memory", "In-memory"),
                            ParamOption::new("none", "Disabled"),
                        ],
                    ),
                    ParamDescriptor::enum_param(
                        "case_policy",
                        "Case collision",
                        "shadow",
                        vec![
                            ParamOption::new("shadow", "Shadow lower"),
                            ParamOption::new("passthrough", "Passthrough"),
                        ],
                    ),
                ]),
            )
            .register_parsed_node(
                "name_sanitizer",
                |id, p: NameSanitizerParams| {
                    let max_segment_len = p
                        .max_segment_len
                        .unwrap_or(name_sanitizer::DEFAULT_MAX_SEGMENT_LEN);
                    if max_segment_len < name_sanitizer::MIN_SEGMENT_LEN {
                        return Err(GraphError::invalid_param(
                            id,
                            format!(
                                "name_sanitizer.max_segment_len must be >= {}",
                                name_sanitizer::MIN_SEGMENT_LEN
                            ),
                        ));
                    }
                    let cfg = NameSanitizerConfig {
                        profile: p.profile,
                        mode: p.mode,
                        disambiguate_case: p.disambiguate_case,
                        max_segment_len,
                    };
                    Ok((NodeWiring::single(&p.input), (p.input, cfg)))
                },
                |ctx, (input, cfg)| {
                    Ok(Arc::new(NameSanitizerNode::new(
                        ctx.input(&input)?,
                        cfg,
                        scope_tag_for(ctx.node_id),
                    )))
                },
            )
            .describe_node(
                NodeDescriptor::new(
                    "name_sanitizer",
                    "Name Sanitizer",
                    NodeCategory::Operator,
                    PortModel::Single,
                    "Rewrite invalid cross-OS filename characters deterministically.",
                )
                .params(vec![
                    ParamDescriptor::enum_param(
                        "profile",
                        "Target OS rules",
                        "windows",
                        vec![
                            ParamOption::new("windows", "Windows / NTFS"),
                            ParamOption::new("posix_strict", "POSIX strict"),
                        ],
                    ),
                    ParamDescriptor::enum_param(
                        "mode",
                        "Replacement mode",
                        "fullwidth",
                        vec![
                            ParamOption::new("fullwidth", "Fullwidth lookalikes"),
                            ParamOption::new("percent", "Percent encoding (%XX)"),
                        ],
                    ),
                    ParamDescriptor::boolean(
                        "disambiguate_case",
                        "Disambiguate case collisions",
                        false,
                    ),
                    ParamDescriptor::integer("max_segment_len", "Max filename length")
                        .default_int(name_sanitizer::DEFAULT_MAX_SEGMENT_LEN as i64)
                        .placeholder("255"),
                ]),
            );
    }
}

#[cfg(feature = "graph")]
pub use graph_binding::register;
