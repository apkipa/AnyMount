//! `anymount-graph` factory registration for the `"mux_mkv"` virtual Matroska remux operator.

use std::sync::Arc;

use anymount_core::{PathMatcherSpec, PathRule, StringOrVec};
use anymount_graph::{
    GraphError, GraphRegistry, NodeCategory, NodeDescriptor, NodeMetric, NodeMetrics, NodeWiring,
    ParamDescriptor, ParamOption, PortModel, hit_rate_percent, scope_tag_for,
};
use serde::Deserialize;

use crate::mkv_builder::parse_fps_str;
use crate::{
    MkvDetectMode, MkvIndexPool, MkvLayout, MuxMkvNode, MuxMkvOptions, MuxMkvPolicyPatch,
};

const DEFAULT_FALLBACK_FPS: &str = "30000/1001";
const DEFAULT_CUE_INTERVAL_MS: u64 = 1000;
const DEFAULT_MAX_CACHED_INDEXES: u64 = 128;

impl NodeMetrics for MkvIndexPool {
    fn snapshot_metrics(&self) -> Vec<NodeMetric> {
        let hits = self.hits();
        let misses = self.misses();
        let mut out = vec![
            NodeMetric::count("indexed_movies", "Indexed MKVs", self.entry_count()),
            NodeMetric::count("cache_capacity", "Index capacity", self.max_entries()),
            NodeMetric::count("index_hits", "Index hits", hits),
            NodeMetric::count("index_misses", "Index misses", misses),
        ];
        if let Some(rate) = hit_rate_percent(hits, misses) {
            out.push(NodeMetric::percent("index_hit_rate", "Index hit rate", rate));
        }
        out
    }
}

fn default_true() -> bool {
    true
}

fn default_suffixes() -> Vec<String> {
    vec![".usm".to_string()]
}

fn default_fallback_fps() -> String {
    DEFAULT_FALLBACK_FPS.to_string()
}

fn default_cue_interval_ms() -> u64 {
    DEFAULT_CUE_INTERVAL_MS
}

fn default_max_cached_indexes() -> u64 {
    DEFAULT_MAX_CACHED_INDEXES
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawMuxMkvRuleParams {
    #[serde(default, rename = "match")]
    match_globs: StringOrVec,
    #[serde(default)]
    regex: StringOrVec,
    #[serde(default)]
    case_sensitive: Option<bool>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    layout: Option<MkvLayout>,
    #[serde(default)]
    detect: Option<MkvDetectMode>,
    #[serde(default)]
    suffixes: Option<Vec<String>>,
    #[serde(default)]
    match_case: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawMuxMkvParams {
    input: String,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default)]
    layout: MkvLayout,
    #[serde(default)]
    detect: MkvDetectMode,
    #[serde(default = "default_suffixes")]
    suffixes: Vec<String>,
    #[serde(default)]
    match_case: bool,
    #[serde(default = "default_fallback_fps")]
    fallback_fps: String,
    #[serde(default = "default_cue_interval_ms")]
    cue_interval_ms: u64,
    #[serde(default = "default_max_cached_indexes")]
    max_cached_indexes: u64,
    #[serde(default)]
    rules: Vec<RawMuxMkvRuleParams>,
}

struct ParsedMuxMkvNode {
    input: String,
    options: MuxMkvOptions,
    max_cached_indexes: u64,
    rules: Vec<PathRule<MuxMkvPolicyPatch>>,
}

/// Registers the `"mux_mkv"` virtual Matroska remux operator into `registry`.
pub fn register(registry: &mut GraphRegistry) {
    registry
        .register_parsed_node(
            "mux_mkv",
            |id, raw: RawMuxMkvParams| {
                if raw.input.trim().is_empty() {
                    return Err(GraphError::invalid_param(id, "input must not be empty"));
                }
                let fps = parse_fps_str(&raw.fallback_fps)
                    .map_err(|e| GraphError::invalid_param(id, e))?;
                if !(200..=10_000).contains(&raw.cue_interval_ms) {
                    return Err(GraphError::invalid_param(
                        id,
                        "cue_interval_ms must be between 200 and 10000",
                    ));
                }
                if !(1..=4096).contains(&raw.max_cached_indexes) {
                    return Err(GraphError::invalid_param(
                        id,
                        "max_cached_indexes must be between 1 and 4096",
                    ));
                }

                let mut parsed_rules = Vec::with_capacity(raw.rules.len());
                for (idx, r) in raw.rules.into_iter().enumerate() {
                    let matcher = PathMatcherSpec::from_parts(
                        r.match_globs.into_vec(),
                        r.regex.into_vec(),
                        r.case_sensitive,
                    );
                    matcher
                        .validate()
                        .map_err(|e| GraphError::invalid_param(id, format!("rules[{idx}]: {e}")))?;
                    let suffixes = r.suffixes.map(|v| {
                        Arc::from(
                            v.into_iter()
                                .map(|s| Arc::<str>::from(s.trim()))
                                .filter(|s| !s.is_empty())
                                .collect::<Vec<_>>(),
                        )
                    });
                    parsed_rules.push(PathRule {
                        matcher,
                        patch: MuxMkvPolicyPatch {
                            enabled: r.enabled,
                            layout: r.layout,
                            detect: r.detect,
                            suffixes,
                            match_case: r.match_case,
                        },
                    });
                }

                let base_suffixes: Vec<String> = raw
                    .suffixes
                    .into_iter()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();

                let wiring = NodeWiring::single(&raw.input);
                Ok((
                    wiring,
                    ParsedMuxMkvNode {
                        input: raw.input,
                        options: MuxMkvOptions {
                            enabled: raw.enabled,
                            layout: raw.layout,
                            detect: raw.detect,
                            suffixes: base_suffixes,
                            match_case: raw.match_case,
                            fallback_fps: fps,
                            cue_interval_ms: raw.cue_interval_ms,
                        },
                        max_cached_indexes: raw.max_cached_indexes,
                        rules: parsed_rules,
                    },
                ))
            },
            |ctx, parsed| {
                let cap = parsed.max_cached_indexes;
                let pool = ctx
                    .registry
                    .get_or_init_observable(ctx.node_id, || MkvIndexPool::new(cap));
                let node = MuxMkvNode::new(
                    ctx.input(&parsed.input)?,
                    parsed.options,
                    pool,
                    scope_tag_for(ctx.node_id),
                )
                .with_rules(parsed.rules)
                .map_err(|e| GraphError::invalid_param(ctx.node_id, e))?;
                Ok(Arc::new(node))
            },
        )
        .describe_node(
            NodeDescriptor::new(
                "mux_mkv",
                "Mux MKV",
                NodeCategory::Operator,
                PortModel::Single,
                "Zero-copy virtual Matroska (.mkv) remuxer combining unpacked video (.ivf/.h264) and PCM audio (.wav) tracks with seekable Cues.",
            )
            .params(vec![
                ParamDescriptor::enum_param(
                    "layout",
                    "Output layout",
                    "collapse",
                    vec![
                        ParamOption::new("collapse", "Collapse folder -> movie.mkv"),
                        ParamOption::new("keep_tracks", "Keep folder + sibling movie.mkv"),
                        ParamOption::new("inside", "Place movie.mkv inside folder"),
                    ],
                )
                .description(
                    "How remuxed .mkv files appear relative to their source track directories.",
                ),
                ParamDescriptor::enum_param(
                    "detect",
                    "Directory detection",
                    "suffix",
                    vec![
                        ParamOption::new("suffix", "By directory suffix (fast, zero-I/O)"),
                        ParamOption::new("content", "By directory contents (scans subdirectories)"),
                    ],
                )
                .description(
                    "Suffix mode only inspects directories matching suffixes (preserving lazy archive unpacking); content mode inspects any directory (best scoped via Path Rules).",
                ),
                ParamDescriptor::string_list("suffixes", "Directory suffixes")
                    .placeholder(".usm")
                    .description(
                        "Directory suffixes matched in suffix mode (default: ['.usm']) and stripped when naming <stem>.mkv.",
                    ),
                ParamDescriptor::boolean("enabled", "Enabled by default", true).advanced(),
                ParamDescriptor::boolean("match_case", "Case-sensitive suffixes", false)
                    .advanced(),
                ParamDescriptor::string("fallback_fps", "Fallback FPS")
                    .default_str(DEFAULT_FALLBACK_FPS)
                    .placeholder("30000/1001")
                    .advanced()
                    .description(
                        "Frame rate used for raw .h264 streams when upstream does not provide video.fps.",
                    ),
                ParamDescriptor::integer("cue_interval_ms", "Cue interval (ms)")
                    .default_int(DEFAULT_CUE_INTERVAL_MS as i64)
                    .advanced()
                    .description(
                        "Target milliseconds between Matroska Cluster / Cue seek points (200..10000).",
                    ),
                ParamDescriptor::integer("max_cached_indexes", "Index cache capacity")
                    .default_int(DEFAULT_MAX_CACHED_INDEXES as i64)
                    .advanced()
                    .description("Maximum number of built virtual MKV indexes kept in memory."),
            ]),
        );
}
